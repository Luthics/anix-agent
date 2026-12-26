//! First-class Always-On `Bot` HTTP API, Cold-Wake Maildir Supervisor, Idle Worker Hibernation,
//! A2A `AgentCard` Export, Pluggable Filter Hook Slots, and Attention-Graded Outbox.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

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
    BotBindingSpec, BotEnvelope, BotEventKind, BotEventTrust, BotExportScope, BotRequest,
    BotRequestAction, BotRequestKind, BotRequestResolution, BotRequestStatus, BotSessionMode,
    BotSkillSpec, BotSpec, BotStore, format_bot_event_prompt, normalize_principal_rules,
    validate_bot_id,
};
use workbench_host::engine::PromptSubmission;
use workbench_proto::{
    ApprovalPolicy, CreateSessionRequest, PromptDelivery, PromptOrigin, now_rfc3339, now_unix_secs,
};

use super::authz::{
    authoritative_resolved_by, can_access_bot_session, can_approve_bot, can_view_bot,
    require_admin, resolve_principal,
};
use super::triggers::format_unified_trigger_redacted;
use super::{AppState, TokenQuery, check_auth, json_err};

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

fn run_proposed_command_sync(cmd: &str, cwd: Option<&std::path::Path>) -> (i32, String) {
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
    match proc_cmd.output() {
        Ok(out) => {
            let code = out.status.code().unwrap_or(-1);
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            const MAX_OUT_BYTES: usize = 16 * 1024;
            if combined.len() > MAX_OUT_BYTES {
                let mut end = MAX_OUT_BYTES;
                while end > 0 && !combined.is_char_boundary(end) {
                    end -= 1;
                }
                combined.truncate(end);
                combined.push_str("\n...[output truncated]");
            }
            (code, combined)
        }
        Err(err) => (-1, format!("failed executing command: {err}")),
    }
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
    let scheduled_timers = bot_store.list_timers(&bot.id).len();
    let trigger_count = triggers_cfg
        .workflows
        .values()
        .filter(|e| e.bot_id().is_some_and(|bid| bid == bot.id))
        .count();
    let memory_bytes = std::fs::metadata(bot_store.memory_path(&bot.id))
        .map(|m| m.len())
        .unwrap_or(0);

    serde_json::json!({
        "bot": bot,
        "state": runtime_state,
        "worker_alive": alive,
        "busy": busy,
        "pending_inbox": pending_inbox,
        "pending_requests": pending_requests,
        "scheduled_timers": scheduled_timers,
        "trigger_count": trigger_count,
        "memory_bytes": memory_bytes,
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
/// - Crash-recovers any `inbox/cur/` items back to `inbox/new/` on startup.
/// - Promotes due `inbox/scheduled/` self-timers to `inbox/new/`.
/// - Cold-wakes dormant bots lazily on inbound events (reusing regular `Session` runtime).
/// - Hibernates idle bot workers once inactive `>= idle_sleep_secs` (0 processes when idle).
pub async fn run_bot_supervisor_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    let store = BotStore::open_default();
    for bot in store.list() {
        let _ = store.requeue_stale_cur(&bot.id);
    }

    let notify = bot_supervisor_notify();
    while !shutdown.load(Ordering::Acquire) {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = notify.notified() => {}
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let now = now_unix_secs();
        let bots = store.list();
        for mut bot in bots {
            let _ = store.promote_due_timers(&bot.id, now);
            let expired_reqs = {
                let _cas = bot_request_cas_lock().lock().ok();
                store.expire_due_requests(&bot.id, now)
            };
            for expired in expired_reqs {
                let mut env = BotEnvelope::new(
                    bot.id.clone(),
                    BotEventKind::RequestReply,
                    BotEventTrust::System,
                    "system:request_timeout",
                    format!(
                        "Request `{}` ({}) expired without a human reply. Proceed with your safe default or close out cleanly.",
                        expired.id, expired.title
                    ),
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

            if bot.enabled && store.pending_inbox_count(&bot.id) > 0 {
                let busy = bot
                    .session_id
                    .as_deref()
                    .map(|sid| state.engine.session_live_state(sid).1)
                    .unwrap_or(false);
                if bot.binding.session_mode == BotSessionMode::PerContext || !busy {
                    if let Some((cur_path, raw_env)) = store.claim_next_event(&bot.id) {
                        match apply_inbound_filters(&bot, raw_env) {
                            Ok(env) => {
                                let eng = state.engine.clone();
                                let store_clone = store.clone();
                                let state_clone = state.clone();
                                let mut bot_clone = bot.clone();
                                let prompt_text = format_bot_event_prompt(&env);
                                let step_id = env.id.clone();
                                let wake_res = tokio::task::spawn_blocking(move || {
                                    let sid = ensure_or_create_bot_session(
                                        &state_clone,
                                        &store_clone,
                                        &mut bot_clone,
                                    )?;
                                    bot_clone.last_wake_at = Some(now_rfc3339());
                                    bot_clone.wake_count = bot_clone.wake_count.saturating_add(1);
                                    let _ = store_clone.save(&bot_clone);
                                    let origin = PromptOrigin::Workflow {
                                        run_id: format!("bot:{}", bot_clone.id),
                                        step: step_id.clone(),
                                    };
                                    eng.submit_prompt(
                                        PromptSubmission {
                                            session_id: sid,
                                            worker_id: None,
                                            text: prompt_text,
                                            media_ids: Vec::new(),
                                            local_media: Vec::new(),
                                            delivery: PromptDelivery::Queue,
                                            message_id: Some(step_id),
                                            visual_ui: Some(false),
                                        },
                                        origin,
                                    )?;
                                    Ok::<BotSpec, String>(bot_clone)
                                })
                                .await;
                                match wake_res {
                                    Ok(Ok(updated_bot)) => {
                                        bot = updated_bot;
                                        store.archive_event(&bot.id, &cur_path);
                                    }
                                    Ok(Err(err)) => {
                                        eprintln!(
                                            "[bot:{}] failed waking bot for `{}`: {err}",
                                            bot.id, env.id
                                        );
                                        // Archive failed delivery so a broken profile/config cannot
                                        // infinite-spin the supervisor; error is logged clearly.
                                        store.archive_event(&bot.id, &cur_path);
                                    }
                                    Err(err) => {
                                        eprintln!("[bot:{}] wake task panicked: {err}", bot.id);
                                        store.archive_event(&bot.id, &cur_path);
                                    }
                                }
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
        }
    }
}

/// List visible Always-On bots with live runtime status (`GET /api/bots`).
pub(super) async fn api_list_bots(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let store = BotStore::open_default();
    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    let items: Vec<serde_json::Value> = store
        .list()
        .iter()
        .filter(|b| can_view_bot(&principal, b))
        .map(|b| compute_bot_runtime_state(&state, b, &store, &cfg, &principal))
        .collect();
    Json(serde_json::json!({ "bots": items })).into_response()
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

    if let Err(err) = store.save(&spec) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    if let Some(mem) = req.memory {
        let _ = store.write_memory(&clean_id, &mem);
    }
    let cfg = load_workflows_config(&default_triggers_config_path()).unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(compute_bot_runtime_state(&state, &spec, &store, &cfg, &principal)),
    )
        .into_response()
}

/// Inspect one bot with its `MEMORY.md`, pending timers, attached triggers, and A2A `AgentCard`.
pub(super) async fn api_get_bot(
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
    let bot = match store.load(&raw_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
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
    let node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
    let agent_card = bot.to_a2a_agent_card(None, node_id);
    let mut summary = compute_bot_runtime_state(&state, &bot, &store, &cfg, &principal);
    if let Some(obj) = summary.as_object_mut() {
        obj.insert("memory".to_owned(), serde_json::json!(memory));
        obj.insert("timers".to_owned(), serde_json::json!(timers));
        obj.insert("requests".to_owned(), serde_json::json!(requests));
        obj.insert("triggers".to_owned(), serde_json::json!(triggers));
        obj.insert("agent_card".to_owned(), agent_card);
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
    if let Err(err) = store.save(&spec) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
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
    let bot = match store.load(&raw_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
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
    let bot = match store.load(&raw_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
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
    let bot = match store.load(&raw_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
    };
    Json(serde_json::json!({
        "bot_id": bot.id,
        "timers": store.list_timers(&bot.id),
    }))
    .into_response()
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
    let bot = match store.load(&raw_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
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
    let bot = match store.load(&raw_id) {
        Ok(b) if can_view_bot(&principal, &b) => b,
        _ => return json_err(StatusCode::NOT_FOUND, format!("bot `{raw_id}` not found")),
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

    let mut exit_code = None;
    let mut output = None;
    if should_exec
        && let Some(ref act) = claimed.action
    {
        let cmd_str = act.cmd.clone();
        let cwd_opt = act.cwd.clone().or_else(|| bot.binding.cwd.clone());
        match tokio::task::spawn_blocking(move || {
            run_proposed_command_sync(&cmd_str, cwd_opt.as_deref())
        })
        .await
        {
            Ok((code, out)) => {
                exit_code = Some(code);
                output = Some(out);
            }
            Err(err) => {
                exit_code = Some(-1);
                output = Some(format!("command runner panicked: {err}"));
            }
        }
    }

    let resolved_by = authoritative_resolved_by(&principal, body.resolved_by.as_deref());
    let answer = body
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    claimed.status = final_status;
    claimed.resolution = Some(BotRequestResolution {
        decision: norm_decision.to_owned(),
        answer: answer.clone(),
        resolved_by: resolved_by.clone(),
        resolved_at_unix: now_unix_secs(),
        exit_code,
        output: output.clone(),
    });
    if let Err(err) = store.save_request(&claimed) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    if let Some(ref hs) = state.hive {
        let _ = hs.mesh_shared.notifications().ack_by_request_id(&claimed.id);
    }

    // Deliver the human's decision back to the bot's Maildir inbox to cold-wake or steer it.
    let mut summary = format!(
        "Human resolved request `{}` ({}): decision = `{norm_decision}`.",
        claimed.id, claimed.title
    );
    if let Some(ref ans) = answer {
        summary.push_str(&format!("\nAnswer: {ans}"));
    }
    if let Some(code) = exit_code {
        summary.push_str(&format!("\nExecuted command exit_code={code}."));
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
        "exit_code": exit_code,
        "output": output,
    }));
    let woken = store.enqueue_event(&env).unwrap_or(false);
    if woken {
        bot_supervisor_notify().notify_one();
    }

    Json(serde_json::json!({
        "ok": true,
        "bot_id": bot.id,
        "request": claimed,
        "wake_event_id": env.id,
        "woken": woken,
    }))
    .into_response()
}
