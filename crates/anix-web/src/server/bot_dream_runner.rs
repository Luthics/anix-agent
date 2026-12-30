//! Zero-config low-effort isolated Dreamer runner, 0ms human preemption, idle auto-`/compact`
//! & auto-Rollover supervisor dispatch, and Admin Dream HTTP endpoints.
//!
//! Architectural guarantees:
//! - Inherits the Bot's own `binding.acp_profile` + `binding.model` (or engine default), forcing
//!   ONLY `effort = Some("low")` + read-only `ApprovalPolicy::Plan` + isolated empty temp `cwd`.
//! - Global `dream_semaphore` (`permits = 1`) prevents thundering-herd quota bursts across bots.
//! - Human messages preempt any running Dreamer in 0ms (`DreamCancelToken`), killing/deleting the
//!   temporary Dreamer session asynchronously without ever blocking the live human turn.
//! - Pre-commit second race recheck discards stale Dream proposals silently if any live activity
//!   arrived while the Dreamer was running.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use workbench_core::bot_dream::{
    BotDreamDecision, BotDreamMode, BotDreamState, DreamApplyReport, DreamIdleMetrics,
    DreamLockGuard, DreamSignalBundle, apply_dream_proposal_with_guardrails, build_dreamer_prompt,
    dream_failure_backoff_secs, evaluate_bot_dream_decision, extract_dream_signal_bundle,
    load_dream_state, parse_dream_proposal, save_dream_state,
};
use workbench_core::bots::{BotSpec, BotStore, validate_bot_id};
use workbench_host::{PromptSubmission, SessionIdleMetrics};
use workbench_proto::{
    ApprovalPolicy, CreateSessionRequest, PromptDelivery, PromptOrigin, TimelineItemKind,
    now_unix_secs,
};

use super::authz::{can_access_bot_session, can_view_bot, require_admin, resolve_principal};
use super::bots::{RolloverOutcome, broadcast_bot_sse, rollover_bot_session_inner};
use super::session_stream::{TrackedTurnState, TurnStepOutcome};
use super::{AppState, TokenQuery, json_err};

/// Hard wall-clock ceiling for one isolated Dreamer LLM turn.
pub(super) const DREAM_HARD_TIMEOUT_SECS: u64 = 180;
/// Minimum interval (seconds) between supervisor idle-Dreaming evaluation sweeps.
pub(super) const DREAM_SUPERVISOR_SWEEP_INTERVAL_SECS: i64 = 60;

/// Zero-dependency async cancellation token backed by `tokio::sync::watch`.
#[derive(Clone, Debug)]
pub struct DreamCancelToken {
    tx: Arc<watch::Sender<bool>>,
}

impl Default for DreamCancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl DreamCancelToken {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        let _ = rx.wait_for(|v| *v).await;
    }
}

/// Live handle tracked in `AppState::in_flight_dreams` for 0ms human preemption.
#[derive(Clone, Debug)]
pub struct InFlightDream {
    pub run_id: String,
    pub mode: BotDreamMode,
    pub started_at_unix: i64,
    pub cancel: DreamCancelToken,
    pub dreamer_session_id: Arc<StdMutex<Option<String>>>,
}

/// Preempt any in-flight Dreamer for `bot_id` in 0ms without blocking the caller.
pub(super) fn preempt_bot_dream(state: &AppState, bot_id: &str) {
    let clean = bot_id.trim();
    if clean.is_empty() {
        return;
    }
    let entry_opt = state
        .in_flight_dreams
        .lock()
        .ok()
        .and_then(|map| map.get(clean).cloned());
    let Some(entry) = entry_opt else {
        return;
    };
    entry.cancel.cancel();
    let dsid_opt = entry
        .dreamer_session_id
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if let Some(dsid) = dsid_opt {
        let engine = state.engine.clone();
        tokio::task::spawn_blocking(move || {
            let _ = engine.execute_command(workbench_proto::ClientCommand::Interrupt {
                session_id: dsid.clone(),
                worker_id: None,
            });
            let _ = engine.delete_session(&dsid);
        });
    }
}

/// If `session_id` belongs to a Bot (`source == "bot:<id>"`), preempt any in-flight Dreamer
/// for that Bot in 0ms.
pub(super) fn preempt_bot_dream_for_session(state: &AppState, session_id: &str) {
    let has_any = state
        .in_flight_dreams
        .lock()
        .map(|m| !m.is_empty())
        .unwrap_or(false);
    if !has_any {
        return;
    }
    let Ok(meta) = state.engine.session_meta(session_id) else {
        return;
    };
    if let Some(bot_id) = meta
        .source
        .as_deref()
        .and_then(|s| s.strip_prefix("bot:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        preempt_bot_dream(state, bot_id);
    }
}

/// Error returned by a [`DreamerExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DreamExecError {
    Cancelled,
    TimedOut,
    Failed(String),
}

impl std::fmt::Display for DreamExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("dreamer preempted by human activity"),
            Self::TimedOut => write!(f, "dreamer timed out after {DREAM_HARD_TIMEOUT_SECS}s"),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Pluggable isolated Dreamer execution backend (production ACP temp-session + test mock).
pub(super) trait DreamerExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        state: &'a AppState,
        bot: &'a BotSpec,
        prompt: &'a str,
        cancel: &'a DreamCancelToken,
        dreamer_sid_slot: &'a Arc<StdMutex<Option<String>>>,
    ) -> Pin<Box<dyn Future<Output = Result<String, DreamExecError>> + Send + 'a>>;
}

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Resolve effective Dreamer session binding (`acp_profile`, `model`, `provider`) by inheriting
/// from `bot.binding` first and falling back to the Bot's active session `SessionMeta` when any
/// field is omitted in `bot.toml`, guaranteeing zero-config same-model low-effort execution.
pub(super) fn resolve_dreamer_session_binding(
    engine: &workbench_host::WorkbenchEngine,
    bot: &BotSpec,
) -> (Option<String>, Option<String>, Option<String>) {
    let mut acp_profile = bot.binding.acp_profile.clone();
    let mut model = bot.binding.model.clone();
    let mut provider = bot.binding.provider.clone();
    if (acp_profile.is_none() || model.is_none() || provider.is_none())
        && let Some(sid) = bot
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && let Some((_, meta)) = engine.session_meta_on_disk_or_open(sid)
    {
        if acp_profile.is_none() {
            acp_profile = meta.acp_profile;
        }
        if model.is_none() {
            model = meta.model;
        }
        if provider.is_none() {
            provider = meta.provider;
        }
    }
    (acp_profile, model, provider)
}

/// Production zero-config read-only Dreamer executor using a hidden ephemeral ACP/Anix session.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct AcpIsolatedDreamerExecutor;

impl DreamerExecutor for AcpIsolatedDreamerExecutor {
    fn execute<'a>(
        &'a self,
        state: &'a AppState,
        bot: &'a BotSpec,
        prompt: &'a str,
        cancel: &'a DreamCancelToken,
        dreamer_sid_slot: &'a Arc<StdMutex<Option<String>>>,
    ) -> Pin<Box<dyn Future<Output = Result<String, DreamExecError>> + Send + 'a>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(DreamExecError::Cancelled);
            }
            let temp_dir_path = std::env::temp_dir().join(format!(
                "anix-dream-{}-{}-{}",
                bot.id,
                now_unix_secs(),
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            fs::create_dir_all(&temp_dir_path)
                .map_err(|e| DreamExecError::Failed(format!("failed creating dream tmpdir: {e}")))?;
            let _tmp_guard = TempDirCleanup(temp_dir_path.clone());

            let (acp_profile, model, provider) =
                resolve_dreamer_session_binding(&state.engine, bot);
            let create_req = CreateSessionRequest {
                model,
                provider,
                effort: Some("low".to_owned()),
                acp_profile,
                acp_resume_session: None,
                cwd: Some(temp_dir_path.display().to_string()),
                policy: Some(ApprovalPolicy::Plan),
                acp_mode: None,
                title: Some(format!("[dream] {}", bot.id)),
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
                source: Some("system:dreamer".to_owned()),
                muted_in_sidebar: true,
                background: true,
            };

            let engine_create = state.engine.clone();
            let snap = tokio::task::spawn_blocking(move || engine_create.create_session(create_req))
                .await
                .map_err(|e| DreamExecError::Failed(e.to_string()))?
                .map_err(DreamExecError::Failed)?;
            let dsid = snap.session_id.clone();

            // Disable restart auto-resume on temporary Dreamer sessions.
            let _ = state.engine.set_session_auto_resume(&dsid, Some(false));
            if let Ok(mut slot) = dreamer_sid_slot.lock() {
                *slot = Some(dsid.clone());
            }

            let run_result = run_isolated_dreamer_turn(state, &dsid, &bot.id, prompt, cancel).await;

            // Guaranteed cleanup on EVERY exit path (success / error / cancel / timeout).
            let eng_clean = state.engine.clone();
            let dsid_clean = dsid.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = eng_clean.execute_command(workbench_proto::ClientCommand::Interrupt {
                    session_id: dsid_clean.clone(),
                    worker_id: None,
                });
                let _ = eng_clean.delete_session(&dsid_clean);
            })
            .await;
            if let Ok(mut slot) = dreamer_sid_slot.lock() {
                *slot = None;
            }

            run_result
        })
    }
}

async fn run_isolated_dreamer_turn(
    state: &AppState,
    dsid: &str,
    bot_id: &str,
    prompt: &str,
    cancel: &DreamCancelToken,
) -> Result<String, DreamExecError> {
    if cancel.is_cancelled() {
        return Err(DreamExecError::Cancelled);
    }

    let mut rx = state.engine.subscribe_events();
    let pre = {
        let eng = state.engine.clone();
        let sid = dsid.to_owned();
        tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid, None))
            .await
            .map_err(|e| DreamExecError::Failed(e.to_string()))?
            .unwrap_or_default()
    };

    let submit_res = {
        let eng = state.engine.clone();
        let submission = PromptSubmission {
            session_id: dsid.to_owned(),
            worker_id: None,
            text: prompt.to_owned(),
            media_ids: Vec::new(),
            local_media: Vec::new(),
            delivery: PromptDelivery::Queue,
            message_id: None,
            visual_ui: Some(false),
        };
        let origin = PromptOrigin::Workflow {
            run_id: format!("dream:{bot_id}"),
            step: "consolidate".to_owned(),
        };
        tokio::task::spawn_blocking(move || eng.submit_prompt_tracked(submission, origin))
            .await
            .map_err(|e| DreamExecError::Failed(e.to_string()))?
            .map_err(DreamExecError::Failed)?
    };

    let deadline = Instant::now() + Duration::from_secs(DREAM_HARD_TIMEOUT_SECS);
    let mut tracker = TrackedTurnState::new(
        Some(submit_res.message_id),
        submit_res.queued,
        true,
        pre.turns,
        pre.completion_seq,
    );

    loop {
        if cancel.is_cancelled() {
            return Err(DreamExecError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(DreamExecError::TimedOut);
        }

        let probe_opt = {
            let eng = state.engine.clone();
            let sid = dsid.to_owned();
            let wid = submit_res.worker_id.clone();
            tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid, Some(&wid)))
                .await
                .map_err(|e| DreamExecError::Failed(e.to_string()))?
        };
        let Some(probe) = probe_opt else {
            return Err(if cancel.is_cancelled() {
                DreamExecError::Cancelled
            } else {
                DreamExecError::Failed("dreamer session closed unexpectedly".to_owned())
            });
        };

        match tracker.step(&probe, now) {
            TurnStepOutcome::Completed => break,
            TurnStepOutcome::PendingApproval => {
                return Err(DreamExecError::Failed(
                    "dreamer blocked on unexpected pending approval".to_owned(),
                ));
            }
            TurnStepOutcome::WaitingInQueue | TurnStepOutcome::Running { .. } => {}
        }

        let step = (deadline - now).min(Duration::from_millis(250));
        tokio::select! {
            _ = cancel.cancelled() => return Err(DreamExecError::Cancelled),
            _ = tokio::time::sleep(step) => {}
            _ = rx.recv() => {}
        }
    }

    if cancel.is_cancelled() {
        return Err(DreamExecError::Cancelled);
    }

    let final_snap = {
        let eng = state.engine.clone();
        let sid = dsid.to_owned();
        tokio::task::spawn_blocking(move || {
            eng.get_session_snapshot_no_focus(&sid, workbench_proto::SnapshotOptions::default())
        })
        .await
        .map_err(|e| DreamExecError::Failed(e.to_string()))?
        .map_err(DreamExecError::Failed)?
    };

    let text = final_snap
        .timeline
        .items
        .iter()
        .rev()
        .find_map(|it| match &it.kind {
            TimelineItemKind::AssistantMessage { text, .. } if !text.trim().is_empty() => {
                Some(text.trim().to_owned())
            }
            _ => None,
        })
        .ok_or_else(|| {
            DreamExecError::Failed("dreamer completed without emitting an assistant JSON reply".to_owned())
        })?;
    Ok(text)
}

/// Outcome returned by [`run_bot_dream_with_executor`] and `POST /api/bots/{id}/dream`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DreamRunOutcome {
    pub ok: bool,
    pub bot_id: String,
    pub mode: BotDreamMode,
    pub status: String,
    pub dry_run: bool,
    pub signal: DreamSignalBundle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<DreamApplyReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollover: Option<RolloverOutcome>,
    pub dream_state: BotDreamState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct InFlightDreamGuard {
    map: Arc<StdMutex<HashMap<String, InFlightDream>>>,
    bot_id: String,
    run_id: String,
}

impl Drop for InFlightDreamGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock()
            && guard
                .get(&self.bot_id)
                .is_some_and(|e| e.run_id == self.run_id)
        {
            guard.remove(&self.bot_id);
        }
    }
}

/// Options controlling one Dream execution pass.
#[derive(Debug, Clone, Copy)]
pub(super) struct DreamRunOptions {
    pub requested_mode: Option<BotDreamMode>,
    pub dry_run: bool,
    pub auto_rollover: bool,
    pub force: bool,
}

/// Execute one controlled Bot Dreaming pass with full 5-guardrail safety, global concurrency cap
/// (`permits = 1`), 0ms human preemption, and pre-commit second race recheck.
pub(super) async fn run_bot_dream_with_executor(
    state: AppState,
    store: BotStore,
    bot_id: String,
    opts: DreamRunOptions,
    executor: Arc<dyn DreamerExecutor>,
) -> Result<DreamRunOutcome, String> {
    let clean_id = validate_bot_id(&bot_id)?;
    let bot = store.load(&clean_id)?;
    let mut dream_state = load_dream_state(&store, &clean_id);
    let now = now_unix_secs();

    let sid = bot.session_id.clone().unwrap_or_default();
    let pre_metrics = if !sid.is_empty() {
        state.engine.session_idle_metrics(&sid)
    } else {
        None
    };

    // Resolve `auto` mode using the same deterministic gating math (defaulting to Light on manual trigger).
    let mode = match opts.requested_mode {
        Some(m) => m,
        None => {
            if let Some(ref m) = pre_metrics {
                let idle_m = build_dream_idle_metrics(&bot, &store, m, now);
                match evaluate_bot_dream_decision(&bot.dream, &dream_state, &idle_m, now) {
                    BotDreamDecision::DeepDreamAndRollover { .. } => BotDreamMode::Deep,
                    _ => BotDreamMode::Light,
                }
            } else {
                BotDreamMode::Light
            }
        }
    };

    // Flush active timeline journals so the 0-LLM extractor sees all recent turns cleanly.
    state.engine.flush_timeline_journals();
    let sessions_dir = state.engine.sessions_dir();
    let bundle = extract_dream_signal_bundle(
        &store,
        &sessions_dir,
        &clean_id,
        &sid,
        &dream_state,
        mode,
        now,
    )?;

    if opts.dry_run {
        return Ok(DreamRunOutcome {
            ok: true,
            bot_id: clean_id,
            mode,
            status: "dry_run".to_owned(),
            dry_run: true,
            signal: bundle,
            report: None,
            rollover: None,
            dream_state,
            error: None,
        });
    }

    if mode == BotDreamMode::Light && !bundle.has_actionable_signal && !opts.force {
        return Ok(DreamRunOutcome {
            ok: true,
            bot_id: clean_id,
            mode,
            status: "skipped_no_signal".to_owned(),
            dry_run: false,
            signal: bundle,
            report: None,
            rollover: None,
            dream_state,
            error: None,
        });
    }

    let run_id = format!("drm_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    // Guardrail 5: atomic `.dream.lock` (`O_CREAT | O_EXCL`).
    let _lock_guard = DreamLockGuard::try_acquire(&store, &clean_id, std::process::id(), &run_id)?;

    let cancel = DreamCancelToken::new();
    let dreamer_sid_slot: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
    let in_flight_entry = InFlightDream {
        run_id: run_id.clone(),
        mode,
        started_at_unix: now,
        cancel: cancel.clone(),
        dreamer_session_id: Arc::clone(&dreamer_sid_slot),
    };
    {
        let mut map = state
            .in_flight_dreams
            .lock()
            .map_err(|_| "in_flight_dreams mutex poisoned".to_owned())?;
        if map.contains_key(&clean_id) {
            return Err(format!("dream already in progress for bot `{clean_id}`"));
        }
        map.insert(clean_id.clone(), in_flight_entry);
    }
    let _flight_guard = InFlightDreamGuard {
        map: Arc::clone(&state.in_flight_dreams),
        bot_id: clean_id.clone(),
        run_id: run_id.clone(),
    };

    broadcast_bot_sse(
        &state,
        "bot_dream_event",
        serde_json::json!({
            "bot_id": clean_id,
            "event": "started",
            "mode": mode.as_str(),
        }),
    );

    // Acquire global single-permit Dream semaphore (prevents 20-bot thundering herd).
    let _permit = tokio::select! {
        _ = cancel.cancelled() => {
            broadcast_bot_sse(
                &state,
                "bot_dream_event",
                serde_json::json!({ "bot_id": clean_id, "event": "preempted", "mode": mode.as_str() }),
            );
            return Ok(DreamRunOutcome {
                ok: true,
                bot_id: clean_id,
                mode,
                status: "preempted".to_owned(),
                dry_run: false,
                signal: bundle,
                report: None,
                rollover: None,
                dream_state,
                error: None,
            });
        }
        acquired = state.dream_semaphore.clone().acquire_owned() => {
            acquired.map_err(|_| "dream semaphore closed".to_owned())?
        }
    };

    let pre_activity_unix = pre_metrics.as_ref().map(|m| m.last_activity_unix).unwrap_or(0);
    let pre_turn_count = pre_metrics.as_ref().map(|m| m.turn_count).unwrap_or(0);
    let prompt = build_dreamer_prompt(&bot, &bundle);

    let exec_res = executor
        .execute(&state, &bot, &prompt, &cancel, &dreamer_sid_slot)
        .await;

    let raw_output = match exec_res {
        Ok(text) => text,
        Err(DreamExecError::Cancelled) => {
            broadcast_bot_sse(
                &state,
                "bot_dream_event",
                serde_json::json!({ "bot_id": clean_id, "event": "preempted", "mode": mode.as_str() }),
            );
            return Ok(DreamRunOutcome {
                ok: true,
                bot_id: clean_id,
                mode,
                status: "preempted".to_owned(),
                dry_run: false,
                signal: bundle,
                report: None,
                rollover: None,
                dream_state,
                error: None,
            });
        }
        Err(err) => {
            let err_msg = err.to_string();
            record_dream_failure(&store, &clean_id, &mut dream_state, mode, &err_msg);
            broadcast_bot_sse(
                &state,
                "bot_dream_event",
                serde_json::json!({
                    "bot_id": clean_id,
                    "event": "failed",
                    "mode": mode.as_str(),
                    "error": err_msg,
                }),
            );
            return Ok(DreamRunOutcome {
                ok: false,
                bot_id: clean_id,
                mode,
                status: "failed".to_owned(),
                dry_run: false,
                signal: bundle,
                report: None,
                rollover: None,
                dream_state,
                error: Some(err_msg),
            });
        }
    };

    let proposal = match parse_dream_proposal(&raw_output) {
        Ok(p) => p,
        Err(err_msg) => {
            record_dream_failure(&store, &clean_id, &mut dream_state, mode, &err_msg);
            broadcast_bot_sse(
                &state,
                "bot_dream_event",
                serde_json::json!({
                    "bot_id": clean_id,
                    "event": "failed",
                    "mode": mode.as_str(),
                    "error": err_msg,
                }),
            );
            return Ok(DreamRunOutcome {
                ok: false,
                bot_id: clean_id,
                mode,
                status: "failed".to_owned(),
                dry_run: false,
                signal: bundle,
                report: None,
                rollover: None,
                dream_state,
                error: Some(err_msg),
            });
        }
    };

    // Pre-commit SECOND race recheck: if human activity arrived or bot became busy / rolled over
    // while Dreamer was running, silently discard proposal without writing disk.
    let live_race_detected = {
        if cancel.is_cancelled() || store.pending_inbox_count(&clean_id) > 0 {
            true
        } else {
            let latest_bot = store.load(&clean_id).ok();
            let latest_sid = latest_bot
                .as_ref()
                .and_then(|b| b.session_id.as_deref())
                .unwrap_or("");
            if !sid.is_empty() && latest_sid != sid {
                true
            } else if !sid.is_empty() {
                let (_, is_busy) = state.engine.session_live_state(&sid);
                let cur_activity = state
                    .engine
                    .session_idle_metrics(&sid)
                    .map(|m| m.last_activity_unix)
                    .unwrap_or(0);
                is_busy || (pre_activity_unix > 0 && cur_activity > pre_activity_unix)
            } else {
                false
            }
        }
    };

    if live_race_detected {
        broadcast_bot_sse(
            &state,
            "bot_dream_event",
            serde_json::json!({ "bot_id": clean_id, "event": "preempted", "mode": mode.as_str() }),
        );
        return Ok(DreamRunOutcome {
            ok: true,
            bot_id: clean_id,
            mode,
            status: "preempted".to_owned(),
            dry_run: false,
            signal: bundle,
            report: None,
            rollover: None,
            dream_state,
            error: None,
        });
    }

    // Commit atomically behind Guardrails 1–4.
    let store_apply = store.clone();
    let bot_id_apply = clean_id.clone();
    let proposal_apply = proposal.clone();
    let report = tokio::task::spawn_blocking(move || {
        apply_dream_proposal_with_guardrails(&store_apply, &bot_id_apply, &proposal_apply)
    })
    .await
    .map_err(|e| e.to_string())??;

    let finish_now = now_unix_secs();

    // Deep Dreaming requires a persisted `HANDOFF.md` before automatic Rollover proceeds.
    if mode == BotDreamMode::Deep && opts.auto_rollover && !report.applied_handoff_md {
        let err_msg =
            "deep dream proposal did not produce a valid HANDOFF.md; rollover aborted".to_owned();
        record_dream_failure(&store, &clean_id, &mut dream_state, mode, &err_msg);
        broadcast_bot_sse(
            &state,
            "bot_dream_event",
            serde_json::json!({
                "bot_id": clean_id,
                "event": "failed",
                "mode": mode.as_str(),
                "error": err_msg,
            }),
        );
        return Ok(DreamRunOutcome {
            ok: false,
            bot_id: clean_id,
            mode,
            status: "failed".to_owned(),
            dry_run: false,
            signal: bundle,
            report: Some(report),
            rollover: None,
            dream_state,
            error: Some(err_msg),
        });
    }

    // Advance durable dream_state.json on success.
    dream_state.last_dream_session_id = (!sid.is_empty()).then(|| sid.clone());
    dream_state.last_dream_seq = bundle.latest_seq;
    dream_state.last_dream_at_unix = finish_now;
    dream_state.last_dream_turn_count = pre_turn_count;
    dream_state.last_mode = Some(mode);
    dream_state.last_summary = Some(report.summary.clone());
    dream_state.last_error = None;
    dream_state.consecutive_failures = 0;
    dream_state.backoff_until_unix = 0;

    let mut rollover_out: Option<RolloverOutcome> = None;
    if mode == BotDreamMode::Deep
        && opts.auto_rollover
        && report.applied_handoff_md
        && !cancel.is_cancelled()
    {
        let st_r = state.clone();
        let store_r = store.clone();
        let bid_r = clean_id.clone();
        let summary_note = Some(report.summary.clone());
        let roll_res = tokio::task::spawn_blocking(move || {
            rollover_bot_session_inner(&st_r, &store_r, &bid_r, summary_note)
        })
        .await
        .map_err(|e| e.to_string())?;
        match roll_res {
            Ok(outcome) => {
                dream_state.last_rollover_at_unix = finish_now;
                dream_state.last_dream_session_id = Some(outcome.session_id.clone());
                dream_state.last_dream_seq = 0;
                dream_state.last_dream_turn_count = 0;
                broadcast_bot_sse(
                    &state,
                    "bot_rollover",
                    serde_json::json!({
                        "bot_id": outcome.bot.id,
                        "previous_session_id": outcome.previous_session_id,
                        "session_id": outcome.session_id,
                        "automatic": true,
                    }),
                );
                rollover_out = Some(outcome);
            }
            Err(err_msg) => {
                record_dream_failure(
                    &store,
                    &clean_id,
                    &mut dream_state,
                    mode,
                    &format!("rollover after deep dream failed: {err_msg}"),
                );
                return Ok(DreamRunOutcome {
                    ok: false,
                    bot_id: clean_id,
                    mode,
                    status: "failed".to_owned(),
                    dry_run: false,
                    signal: bundle,
                    report: Some(report),
                    rollover: None,
                    dream_state,
                    error: Some(err_msg),
                });
            }
        }
    }

    let _ = save_dream_state(&store, &clean_id, &dream_state);
    if !report.updated_goals.is_empty() {
        broadcast_bot_sse(
            &state,
            "bot_goals_changed",
            serde_json::json!({ "bot_id": clean_id }),
        );
    }
    broadcast_bot_sse(
        &state,
        "bot_dream_event",
        serde_json::json!({
            "bot_id": clean_id,
            "event": "completed",
            "mode": mode.as_str(),
            "summary": report.summary,
            "rolled_over": rollover_out.is_some(),
        }),
    );

    Ok(DreamRunOutcome {
        ok: true,
        bot_id: clean_id,
        mode,
        status: if rollover_out.is_some() {
            "rolled_over".to_owned()
        } else {
            "applied".to_owned()
        },
        dry_run: false,
        signal: bundle,
        report: Some(report),
        rollover: rollover_out,
        dream_state,
        error: None,
    })
}

fn record_dream_failure(
    store: &BotStore,
    bot_id: &str,
    dream_state: &mut BotDreamState,
    mode: BotDreamMode,
    err: &str,
) {
    let now = now_unix_secs();
    dream_state.consecutive_failures = dream_state.consecutive_failures.saturating_add(1);
    let backoff = dream_failure_backoff_secs(dream_state.consecutive_failures);
    dream_state.backoff_until_unix = now.saturating_add(backoff);
    dream_state.last_mode = Some(mode);
    dream_state.last_error = Some(err.chars().take(400).collect());
    let _ = save_dream_state(store, bot_id, dream_state);
}

fn record_compact_failure(
    store: &BotStore,
    bot_id: &str,
    dream_state: &mut BotDreamState,
    err: &str,
) {
    let now = now_unix_secs();
    dream_state.consecutive_failures = dream_state.consecutive_failures.saturating_add(1);
    let backoff = dream_failure_backoff_secs(dream_state.consecutive_failures);
    dream_state.backoff_until_unix = now.saturating_add(backoff);
    dream_state.last_error = Some(format!("auto /compact failed: {err}").chars().take(400).collect());
    let _ = save_dream_state(store, bot_id, dream_state);
}

struct InFlightCompactGuard {
    set: Arc<StdMutex<HashSet<String>>>,
    bot_id: String,
}

impl Drop for InFlightCompactGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.set.lock() {
            g.remove(&self.bot_id);
        }
    }
}

/// Execute one guarded idle native `/compact` pass for a bot.
/// Records exponential failure backoff if `trigger_session_compact` fails so a failing backend
/// never causes a 60s retry storm, and holds an `in_flight_compacts` slot against concurrent dupes.
pub(super) async fn run_idle_compact_for_bot(
    state: AppState,
    store: BotStore,
    bot_id: String,
    session_id: String,
    tokens: Option<u64>,
) -> bool {
    let acquired = state
        .in_flight_compacts
        .lock()
        .map(|mut set| set.insert(bot_id.clone()))
        .unwrap_or(false);
    if !acquired {
        return false;
    }
    let _guard = InFlightCompactGuard {
        set: Arc::clone(&state.in_flight_compacts),
        bot_id: bot_id.clone(),
    };

    let eng = state.engine.clone();
    let sid_inner = session_id.clone();
    let res = tokio::task::spawn_blocking(move || eng.trigger_session_compact(&sid_inner)).await;
    match res {
        Ok(Ok(())) => {
            let mut ds = load_dream_state(&store, &bot_id);
            ds.last_compact_at_unix = now_unix_secs();
            ds.last_compact_tokens = tokens;
            ds.consecutive_failures = 0;
            ds.backoff_until_unix = 0;
            ds.last_error = None;
            let _ = save_dream_state(&store, &bot_id, &ds);
            broadcast_bot_sse(
                &state,
                "bot_dream_event",
                serde_json::json!({
                    "bot_id": bot_id,
                    "event": "auto_compact",
                    "tokens": tokens,
                }),
            );
            true
        }
        Ok(Err(err)) => {
            eprintln!("[bot:{bot_id}] idle /compact failed (entering backoff): {err}");
            let mut ds = load_dream_state(&store, &bot_id);
            record_compact_failure(&store, &bot_id, &mut ds, &err);
            broadcast_bot_sse(
                &state,
                "bot_dream_event",
                serde_json::json!({
                    "bot_id": bot_id,
                    "event": "auto_compact_failed",
                    "error": err,
                }),
            );
            false
        }
        Err(err) => {
            let msg = err.to_string();
            eprintln!("[bot:{bot_id}] idle /compact task panicked (entering backoff): {msg}");
            let mut ds = load_dream_state(&store, &bot_id);
            record_compact_failure(&store, &bot_id, &mut ds, &msg);
            false
        }
    }
}

pub(super) fn build_dream_idle_metrics(
    bot: &BotSpec,
    store: &BotStore,
    session_metrics: &SessionIdleMetrics,
    now_unix: i64,
) -> DreamIdleMetrics {
    let idle_secs = if session_metrics.last_activity_unix > 0 {
        now_unix
            .saturating_sub(session_metrics.last_activity_unix)
            .max(0) as u64
    } else {
        0
    };
    let session_age_secs = if session_metrics.created_at_unix > 0 {
        now_unix
            .saturating_sub(session_metrics.created_at_unix)
            .max(0) as u64
    } else {
        0
    };
    let memory_bytes = fs::metadata(store.memory_path(&bot.id))
        .map(|m| m.len() as usize)
        .unwrap_or(0);
    DreamIdleMetrics {
        bot_enabled: bot.enabled,
        busy: session_metrics.busy,
        compacting: session_metrics.compacting,
        pending_inbox: store.pending_inbox_count(&bot.id),
        pending_approvals: session_metrics.pending_approvals_count,
        pending_elicitations: session_metrics.pending_elicitations_count,
        supports_compact: session_metrics.supports_compact,
        session_id: bot.session_id.clone(),
        last_context_tokens: session_metrics.last_context_tokens,
        turn_count: session_metrics.turn_count,
        session_age_secs,
        idle_secs,
        memory_bytes,
    }
}

/// Evaluate one Bot during the supervisor's low-frequency idle maintenance sweep and dispatch
/// Deep Dreaming + Rollover, Idle native `/compact`, or Light Dreaming asynchronously.
pub(super) fn evaluate_and_dispatch_idle_bot_maintenance(
    state: &AppState,
    store: &BotStore,
    bot: &BotSpec,
    now_unix: i64,
) {
    if !bot.enabled || !bot.dream.enabled {
        return;
    }
    let Some(ref sid) = bot.session_id else {
        return;
    };
    if sid.trim().is_empty() {
        return;
    }
    let already_running = state
        .in_flight_dreams
        .lock()
        .map(|m| m.contains_key(&bot.id))
        .unwrap_or(false)
        || state
            .in_flight_compacts
            .lock()
            .map(|s| s.contains(&bot.id))
            .unwrap_or(false);
    if already_running {
        return;
    }
    let Some(sm) = state.engine.session_idle_metrics(sid) else {
        return;
    };
    let dream_state = load_dream_state(store, &bot.id);
    let metrics = build_dream_idle_metrics(bot, store, &sm, now_unix);
    match evaluate_bot_dream_decision(&bot.dream, &dream_state, &metrics, now_unix) {
        BotDreamDecision::None => {}
        BotDreamDecision::DeepDreamAndRollover { reason } => {
            let st_c = state.clone();
            let store_c = store.clone();
            let bid = bot.id.clone();
            eprintln!("[bot:{bid}] scheduling idle Deep Dream + Rollover ({reason})");
            tokio::spawn(async move {
                let exec: Arc<dyn DreamerExecutor> = Arc::new(AcpIsolatedDreamerExecutor);
                if let Err(err) = run_bot_dream_with_executor(
                    st_c,
                    store_c,
                    bid.clone(),
                    DreamRunOptions {
                        requested_mode: Some(BotDreamMode::Deep),
                        dry_run: false,
                        auto_rollover: true,
                        force: false,
                    },
                    exec,
                )
                .await
                {
                    eprintln!("[bot:{bid}] idle Deep Dream failed: {err}");
                }
            });
        }
        BotDreamDecision::IdleCompact { reason } => {
            let st_c = state.clone();
            let store_c = store.clone();
            let bid = bot.id.clone();
            let sid_c = sid.clone();
            let tokens = sm.last_context_tokens;
            eprintln!("[bot:{bid}] triggering idle native /compact ({reason})");
            tokio::spawn(async move {
                let _ = run_idle_compact_for_bot(st_c, store_c, bid, sid_c, tokens).await;
            });
        }
        BotDreamDecision::LightDream { reason } => {
            let st_c = state.clone();
            let store_c = store.clone();
            let bid = bot.id.clone();
            eprintln!("[bot:{bid}] scheduling idle Light Dream ({reason})");
            tokio::spawn(async move {
                let exec: Arc<dyn DreamerExecutor> = Arc::new(AcpIsolatedDreamerExecutor);
                if let Err(err) = run_bot_dream_with_executor(
                    st_c,
                    store_c,
                    bid.clone(),
                    DreamRunOptions {
                        requested_mode: Some(BotDreamMode::Light),
                        dry_run: false,
                        auto_rollover: false,
                        force: false,
                    },
                    exec,
                )
                .await
                {
                    eprintln!("[bot:{bid}] idle Light Dream failed: {err}");
                }
            });
        }
    }
}

/// Build the JSON payload returned by `GET /api/bots/{id}/dream-status` and embedded in
/// `GET /api/bots/{id}` (NEVER embedded in `GET /api/bots?summary=1`).
pub(super) fn build_bot_dream_status_json(
    state: &AppState,
    store: &BotStore,
    bot: &BotSpec,
) -> serde_json::Value {
    let dream_state = load_dream_state(store, &bot.id);
    let metrics = bot
        .session_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|sid| state.engine.session_idle_metrics(sid));
    let running_entry = state
        .in_flight_dreams
        .lock()
        .ok()
        .and_then(|m| m.get(&bot.id).cloned());
    serde_json::json!({
        "ok": true,
        "bot_id": bot.id,
        "dream_state": dream_state,
        "policy": bot.dream,
        "metrics": metrics,
        "running": running_entry.is_some(),
        "running_mode": running_entry.as_ref().map(|e| e.mode.as_str()),
        "running_started_at_unix": running_entry.as_ref().map(|e| e.started_at_unix),
    })
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct DreamBotRequest {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub dry_run: Option<bool>,
    #[serde(default)]
    pub rollover: Option<bool>,
    #[serde(default)]
    pub force: Option<bool>,
}

/// Core testable handler for `POST /api/bots/{id}/dream` (strict `require_admin`).
pub(super) async fn dream_bot_in_store(
    state: AppState,
    store: BotStore,
    principal: hive_auth::Principal,
    raw_id: String,
    req: DreamBotRequest,
    executor: Arc<dyn DreamerExecutor>,
) -> Response {
    if let Err(resp) = require_admin(&principal, "trigger bot dreaming") {
        return resp;
    }
    let clean_id = match validate_bot_id(&raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    if store.load(&clean_id).is_err() {
        return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found"));
    }
    let requested_mode = match req
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        None => None,
        Some(raw) => match BotDreamMode::parse_str(raw) {
            Ok(m) => Some(m),
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        },
    };
    let dry_run = req.dry_run.unwrap_or(false);
    let auto_rollover = req.rollover.unwrap_or(true);
    let force = req.force.unwrap_or(false);

    match run_bot_dream_with_executor(
        state,
        store,
        clean_id,
        DreamRunOptions {
            requested_mode,
            dry_run,
            auto_rollover,
            force,
        },
        executor,
    )
    .await
    {
        Ok(outcome) => Json(outcome).into_response(),
        Err(err) if err.contains("already in progress") || err.contains("dream lock already held") => {
            json_err(StatusCode::CONFLICT, err)
        }
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// Trigger or dry-run Bot Dreaming (`POST /api/bots/{id}/dream`, admin-only).
pub(super) async fn api_dream_bot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<DreamBotRequest>>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let exec: Arc<dyn DreamerExecutor> = Arc::new(AcpIsolatedDreamerExecutor);
    dream_bot_in_store(state, BotStore::open_default(), principal, raw_id, req, exec).await
}

/// Core testable handler for `GET /api/bots/{id}/dream-status`.
pub(super) fn get_bot_dream_status_in_store(
    state: &AppState,
    store: &BotStore,
    principal: &hive_auth::Principal,
    raw_id: &str,
) -> Response {
    let clean_id = match validate_bot_id(raw_id) {
        Ok(id) => id,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let bot = match store.load(&clean_id) {
        Ok(b) if can_view_bot(principal, &b) || can_access_bot_session(principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{clean_id}` not found")),
    };
    Json(build_bot_dream_status_json(state, store, &bot)).into_response()
}

/// Read Bot Dreaming status, policy, and live context/idle metrics (`GET /api/bots/{id}/dream-status`).
pub(super) async fn api_get_bot_dream_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    get_bot_dream_status_in_store(&state, &BotStore::open_default(), &principal, &raw_id)
}
