//! Unified Event Trigger Bus (`cron` | `once` | `webhook` | `store` | `hive`) routing
//! deterministically to either a durable `Workflow` script or a first-class Always-On `Bot`.
//!
//! Single source of truth: `~/.config/anix/workflows.toml` (or `triggers.toml` when present),
//! shared by `GET/PUT/DELETE /api/triggers*`, `POST /api/hooks/{slug}`, and legacy `/api/workflows/*`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anix_workflow::config::{
    ConcurrencyPolicy, CronExpr, HiveTriggerSpec, MissedTriggerPolicy, StoreTriggerSpec,
    TriggerTarget, WebhookTriggerSpec, WorkflowTriggerEntry, default_triggers_config_path,
    generate_webhook_secret, load_workflows_config, save_workflows_config,
    validate_store_key_prefix, validate_store_namespace, validate_webhook_slug,
    verify_webhook_auth,
};
use anix_workflow::runner::{TriggerOutcome, trigger_workflow_run};
use anix_workflow::spec::resolve_workflow_target;
use anix_workflow::store::RunStore;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use workbench_core::bots::{BotEnvelope, BotEventKind, BotEventTrust, BotStore, validate_bot_id};

use super::{AppState, TokenQuery, check_auth, json_err, verified_audit_caller};

/// Result of dispatching any centralized trigger entry to its configured target.
#[derive(Debug, Clone)]
pub(super) enum TriggerDispatchOutcome {
    Workflow(TriggerOutcome),
    Bot {
        bot_id: String,
        event_id: String,
        enqueued: bool,
        deduplicated: bool,
    },
}

impl TriggerDispatchOutcome {
    pub(super) fn to_json(&self, trigger_name: &str) -> serde_json::Value {
        match self {
            Self::Workflow(outcome) => serde_json::json!({
                "ok": true,
                "trigger": trigger_name,
                "target_kind": "workflow",
                "workflow": trigger_name,
                "run_id": outcome.run_id,
                "status": outcome.status,
                "deduplicated": outcome.deduplicated,
                "queued": outcome.queued,
                "skipped_reason": outcome.skipped_reason,
            }),
            Self::Bot {
                bot_id,
                event_id,
                enqueued,
                deduplicated,
            } => serde_json::json!({
                "ok": true,
                "trigger": trigger_name,
                "target_kind": "bot",
                "bot_id": bot_id,
                "event_id": event_id,
                "status": if *deduplicated { "deduplicated" } else if *enqueued { "enqueued" } else { "skipped" },
                "enqueued": enqueued,
                "deduplicated": deduplicated,
            }),
        }
    }

    pub(super) fn http_status(&self) -> StatusCode {
        match self {
            Self::Workflow(outcome) => {
                if outcome.deduplicated || outcome.run_id.is_none() {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                }
            }
            Self::Bot {
                enqueued,
                deduplicated,
                ..
            } => {
                if *deduplicated || !*enqueued {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                }
            }
        }
    }
}

/// Dispatch a centralized trigger entry (`cron`, `once`, `webhook`, `store`, `hive`) to its
/// target (`Workflow` script or Always-On `Bot` Maildir inbox).
#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_trigger_entry(
    run_store: &RunStore,
    trigger_name: &str,
    entry: &WorkflowTriggerEntry,
    trigger_kind: &str,
    extra_inputs: BTreeMap<String, String>,
    raw_input_payload: Option<Vec<u8>>,
    caller_node: Option<String>,
    dedup_scope_key: Option<&str>,
    max_policy_override: Option<String>,
) -> Result<TriggerDispatchOutcome, String> {
    match entry.effective_target()? {
        TriggerTarget::Workflow { .. } => {
            let outcome = trigger_workflow_run(
                run_store,
                trigger_name,
                entry,
                trigger_kind,
                extra_inputs,
                raw_input_payload,
                caller_node,
                dedup_scope_key,
                max_policy_override,
            )?;
            Ok(TriggerDispatchOutcome::Workflow(outcome))
        }
        TriggerTarget::Bot { bot_id, prompt } => {
            let clean_bot = validate_bot_id(&bot_id)?;
            let bot_store = BotStore::open_default();
            let bot = bot_store.load(&clean_bot)?;
            if !bot.enabled {
                return Ok(TriggerDispatchOutcome::Bot {
                    bot_id: clean_bot,
                    event_id: String::new(),
                    enqueued: false,
                    deduplicated: false,
                });
            }
            let (kind, trust) = match trigger_kind {
                "cron" => (BotEventKind::Cron, BotEventTrust::System),
                "once" => (BotEventKind::Once, BotEventTrust::Owner),
                "webhook" => (BotEventKind::Webhook, BotEventTrust::Untrusted),
                "store" => (BotEventKind::Store, BotEventTrust::System),
                "hive" => (BotEventKind::Hive, BotEventTrust::Untrusted),
                _ => (BotEventKind::External, BotEventTrust::Untrusted),
            };
            let source = match caller_node.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(node) => format!("trigger:{trigger_name}@{node}"),
                None => format!("trigger:{trigger_name}"),
            };
            let prompt_text = if prompt.trim().is_empty() {
                format!("Triggered by `{trigger_name}` ({trigger_kind}).")
            } else {
                prompt
            };
            let mut env = BotEnvelope::new(clean_bot.clone(), kind, trust, source, prompt_text);
            env.dedup_key = dedup_scope_key.map(str::to_owned);
            if let Some(bytes) = raw_input_payload
                && !bytes.is_empty()
            {
                let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_else(
                    |_| serde_json::json!({ "raw": String::from_utf8_lossy(&bytes).into_owned() }),
                );
                env.payload = Some(parsed);
            }
            let enqueued = bot_store.enqueue_event(&env)?;
            if enqueued {
                super::bots::bot_supervisor_notify().notify_one();
            }
            Ok(TriggerDispatchOutcome::Bot {
                bot_id: clean_bot,
                event_id: env.id,
                enqueued,
                deduplicated: !enqueued,
            })
        }
    }
}

/// Dedicated first-class Trigger Scheduler daemon loop.
///
/// Independently evaluates centralized UTC Cron schedules and one-shot `once` triggers from
/// `~/.config/anix/triggers.toml` (falling back to legacy `workflows.toml`) and dispatches
/// cleanly to either a `Bot` or a `Workflow` target.
pub async fn run_trigger_scheduler_loop(shutdown: Arc<AtomicBool>) {
    let run_store = RunStore::open_default();
    let mut last_cron_minute: i64 = -1;

    while !shutdown.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let now_unix = workbench_proto::now_unix_secs();
        let cur_minute = now_unix.div_euclid(60);
        let cfg_path = default_triggers_config_path();
        let Ok(mut cfg) = load_workflows_config(&cfg_path) else {
            continue;
        };

        let mut cfg_dirty = false;
        if cur_minute != last_cron_minute {
            last_cron_minute = cur_minute;
            let minute_ts = cur_minute * 60;
            for (name, entry) in &cfg.workflows {
                if !entry.enabled {
                    continue;
                }
                let Some(ref cron_str) = entry.schedule else {
                    continue;
                };
                if let Ok(expr) = CronExpr::parse(cron_str)
                    && expr.matches_unix_utc(minute_ts)
                {
                    let dedup = format!("cron:{name}:{cur_minute}");
                    let _ = dispatch_trigger_entry(
                        &run_store,
                        name,
                        entry,
                        "cron",
                        BTreeMap::new(),
                        None,
                        None,
                        Some(&dedup),
                        entry.max_policy.clone(),
                    );
                }
            }
        }

        for (name, entry) in &mut cfg.workflows {
            if !entry.enabled || entry.fired_at_unix.is_some() {
                continue;
            }
            let Some(due) = entry.fire_at_unix else {
                continue;
            };
            if now_unix >= due {
                let dedup = format!("once:{name}:{due}");
                let _ = dispatch_trigger_entry(
                    &run_store,
                    name,
                    entry,
                    "once",
                    BTreeMap::new(),
                    None,
                    None,
                    Some(&dedup),
                    entry.max_policy.clone(),
                );
                entry.fired_at_unix = Some(now_unix);
                entry.enabled = false;
                cfg_dirty = true;
            }
        }

        if cfg_dirty {
            let _ = save_workflows_config(&cfg_path, &cfg);
        }
    }
}

/// Fire any enabled `store` triggers configured in the centralized trigger registry whose
/// `(namespace, key_prefix, include_deletes)` filter matches newly persisted `PeerStore` records.
pub(super) fn trigger_store_events_for_records(
    records: &[workbench_core::peer_store::StoreRecord],
    source: &str,
    source_workflow: Option<&str>,
) {
    if records.is_empty() {
        return;
    }
    let cfg_path = default_triggers_config_path();
    let Ok(cfg) = load_workflows_config(&cfg_path) else {
        return;
    };
    let has_any = cfg
        .workflows
        .values()
        .any(|e| e.enabled && e.store.is_some());
    if !has_any {
        return;
    }

    let run_store = RunStore::open_default();
    for (trig_name, entry) in &cfg.workflows {
        if !entry.enabled {
            continue;
        }
        let Some(ref store_spec) = entry.store else {
            continue;
        };
        if !store_spec.allow_self_trigger
            && source_workflow.is_some_and(|src| src.eq_ignore_ascii_case(trig_name))
        {
            continue;
        }
        let mut matched: Vec<&workbench_core::peer_store::StoreRecord> = records
            .iter()
            .filter(|r| store_spec.matches(&r.ns, &r.key, r.deleted))
            .collect();
        if matched.is_empty() {
            continue;
        }
        matched.sort_by(|a, b| {
            a.ts_ms
                .cmp(&b.ts_ms)
                .then_with(|| a.key.cmp(&b.key))
                .then_with(|| a.origin_node.cmp(&b.origin_node))
        });

        let mut dedup_sig = format!("store:{trig_name}");
        for r in &matched {
            dedup_sig.push('|');
            dedup_sig.push_str(&r.ns);
            dedup_sig.push(':');
            dedup_sig.push_str(&r.key);
            dedup_sig.push('@');
            dedup_sig.push_str(&r.ts_ms.to_string());
            dedup_sig.push('#');
            dedup_sig.push_str(&r.origin_node);
            if r.deleted {
                dedup_sig.push_str("!del");
            }
        }
        let dedup_key = format!(
            "store:{trig_name}:{}",
            anix_workflow::sha256_hex(dedup_sig.as_bytes())
        );
        let primary = matched[matched.len() - 1];

        let payload = serde_json::json!({
            "trigger": "store",
            "workflow": trig_name,
            "source": source,
            "namespace": primary.ns,
            "key": primary.key,
            "origin_node": primary.origin_node,
            "ts_ms": primary.ts_ms,
            "deleted": primary.deleted,
            "value": primary.value,
            "records": matched,
        });
        let raw_bytes = serde_json::to_vec_pretty(&payload).ok();
        let _ = dispatch_trigger_entry(
            &run_store,
            trig_name,
            entry,
            "store",
            BTreeMap::new(),
            raw_bytes,
            Some(primary.origin_node.clone()),
            Some(&dedup_key),
            entry.max_policy.clone(),
        );
    }
}

fn compute_next_fire_unix(e: &WorkflowTriggerEntry, now_unix: i64) -> Option<i64> {
    if !e.enabled {
        return None;
    }
    let next_cron = e
        .schedule
        .as_deref()
        .and_then(|s| CronExpr::parse(s).ok())
        .and_then(|expr| expr.next_unix_utc(now_unix));
    let next_once = if e.fired_at_unix.is_none() {
        e.fire_at_unix.filter(|&ts| ts >= now_unix)
    } else {
        None
    };
    match (next_cron, next_once) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(super) fn format_unified_trigger_redacted(
    name: &str,
    e: &WorkflowTriggerEntry,
) -> serde_json::Value {
    let now_unix = workbench_proto::now_unix_secs();
    let next_fire_unix = compute_next_fire_unix(e, now_unix);
    let (target_kind, target_json) = match e.effective_target() {
        Ok(TriggerTarget::Bot { bot_id, prompt }) => (
            "bot",
            serde_json::json!({
                "kind": "bot",
                "bot_id": bot_id,
                "prompt": prompt,
            }),
        ),
        Ok(TriggerTarget::Workflow { path, cwd }) => (
            "workflow",
            serde_json::json!({
                "kind": "workflow",
                "path": path,
                "cwd": cwd,
            }),
        ),
        Err(_) => (
            "workflow",
            serde_json::json!({
                "kind": "workflow",
                "path": e.path,
                "cwd": e.cwd,
            }),
        ),
    };

    serde_json::json!({
        "name": name,
        "target_kind": target_kind,
        "target": target_json,
        "path": if e.path.as_os_str().is_empty() { None } else { Some(&e.path) },
        "cwd": e.cwd,
        "enabled": e.enabled,
        "schedule": e.schedule,
        "fire_at_unix": e.fire_at_unix,
        "fired_at_unix": e.fired_at_unix,
        "next_fire_unix": next_fire_unix,
        "concurrency": e.concurrency,
        "missed_trigger": e.missed_trigger,
        "webhook": e.webhook.as_ref().map(|w| serde_json::json!({
            "slug": w.slug,
            "path": format!("/api/hooks/{}", w.slug),
            "legacy_path": format!("/api/workflows/hooks/{}", w.slug),
            "configured": true,
        })),
        "hive": e.hive,
        "store": e.store,
        "max_policy": e.max_policy,
    })
}

#[derive(Debug, Deserialize)]
pub(super) struct ListTriggersQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    bot_id: Option<String>,
}

/// List all centralized triggers (`GET /api/triggers`), optionally filtered by `target` or `bot_id`.
pub(super) async fn api_list_triggers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListTriggersQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let cfg_path = default_triggers_config_path();
    let cfg = load_workflows_config(&cfg_path).unwrap_or_default();
    let target_filter = q
        .target
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let bot_filter = q
        .bot_id
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let triggers: Vec<serde_json::Value> = cfg
        .workflows
        .iter()
        .filter(|(_, e)| {
            if let Some(ref tf) = target_filter {
                let kind = if e.is_bot_target() { "bot" } else { "workflow" };
                if kind != tf.as_str() {
                    return false;
                }
            }
            if let Some(ref bf) = bot_filter {
                if e.bot_id().map(str::to_ascii_lowercase).as_deref() != Some(bf.as_str()) {
                    return false;
                }
            }
            true
        })
        .map(|(name, e)| format_unified_trigger_redacted(name, e))
        .collect();

    let bot_store = BotStore::open_default();
    let mut bot_timers: Vec<serde_json::Value> = Vec::new();
    for bot in bot_store.list() {
        if let Some(ref bf) = bot_filter
            && !bot.id.eq_ignore_ascii_case(bf)
        {
            continue;
        }
        if target_filter.as_deref() == Some("workflow") {
            continue;
        }
        for tm in bot_store.list_timers(&bot.id) {
            bot_timers.push(serde_json::json!({
                "id": tm.id,
                "bot_id": bot.id,
                "bot_name": bot.name,
                "fire_at_unix": tm.fire_at_unix,
                "created_at_unix": tm.created_at_unix,
                "source": tm.source,
                "prompt": tm.prompt,
            }));
        }
    }
    bot_timers.sort_by_key(|v| v["fire_at_unix"].as_i64().unwrap_or(i64::MAX));

    Json(serde_json::json!({
        "triggers": triggers,
        "bot_timers": bot_timers,
        "config_path": cfg_path,
    }))
    .into_response()
}

/// Fire any centralized trigger immediately on demand (`POST /api/triggers/{name}/run`).
pub(super) async fn api_run_trigger_now(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_name): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "manual trigger runs may only be invoked by the local human administrator",
        );
    }
    let name = raw_name.trim();
    let cfg_path = default_triggers_config_path();
    let cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let Some(entry) = cfg.workflows.get(name) else {
        return json_err(StatusCode::NOT_FOUND, format!("trigger `{name}` not found"));
    };
    let run_store = RunStore::open_default();
    match dispatch_trigger_entry(
        &run_store,
        name,
        entry,
        "manual",
        BTreeMap::new(),
        None,
        None,
        None,
        entry.max_policy.clone(),
    ) {
        Ok(outcome) => (outcome.http_status(), Json(outcome.to_json(name))).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub(super) struct UpsertTriggerRequest {
    /// `"bot"` or `"workflow"` (inferred as `"bot"` when `bot_id` is set, else `"workflow"`).
    #[serde(default)]
    target_kind: Option<String>,
    /// Workflow script path (required for `workflow` targets).
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    /// Bot identifier (required for `bot` targets).
    #[serde(default)]
    bot_id: Option<String>,
    /// Prompt text delivered when a `bot` trigger fires.
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    /// Optional 5-field UTC cron expression.
    #[serde(default)]
    schedule: Option<String>,
    /// Optional one-shot UTC unix timestamp (`once` trigger).
    #[serde(default)]
    fire_at_unix: Option<i64>,
    /// Optional relative delay in seconds for a one-shot trigger (converted to `fire_at_unix`).
    #[serde(default)]
    delay_secs: Option<u64>,
    #[serde(default)]
    concurrency: Option<String>,
    #[serde(default)]
    missed_trigger: Option<String>,
    #[serde(default)]
    webhook_slug: Option<String>,
    #[serde(default)]
    webhook_secret: Option<String>,
    #[serde(default)]
    rotate_webhook_secret: bool,
    #[serde(default)]
    clear_webhook: bool,
    #[serde(default)]
    hive_allow: Vec<String>,
    #[serde(default)]
    store_namespace: Option<String>,
    #[serde(default)]
    store_key_prefix: Option<String>,
    #[serde(default)]
    store_include_deletes: bool,
    #[serde(default)]
    store_allow_self: bool,
    #[serde(default)]
    max_policy: Option<String>,
}

/// Local human administrator unified trigger create/update (`PUT /api/triggers/{name}`).
pub(super) async fn api_put_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_name): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<UpsertTriggerRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "triggers may only be configured by the local human administrator",
        );
    }

    let name = match anix_workflow::validate_step_key(&raw_name) {
        Ok(n) => n,
        Err(err) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid trigger name: {err}"),
            );
        }
    };

    let inferred_kind = req
        .target_kind
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if req
                .bot_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                "bot".to_owned()
            } else {
                "workflow".to_owned()
            }
        });

    let cfg_path = default_triggers_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let existing = cfg.workflows.get(&name).cloned();
    let default_cwd = PathBuf::from(state.engine.host_info().cwd);

    let (wf_path, wf_cwd, target) = match inferred_kind.as_str() {
        "bot" => {
            let raw_bot = req
                .bot_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| existing.as_ref().and_then(|e| e.bot_id()));
            let Some(raw_bot) = raw_bot else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "bot trigger requires `bot_id`",
                );
            };
            let bot_id = match validate_bot_id(raw_bot) {
                Ok(id) => id,
                Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
            };
            let bot_store = BotStore::open_default();
            if bot_store.load(&bot_id).is_err() {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("bot `{bot_id}` does not exist"),
                );
            }
            let prompt = req.prompt.unwrap_or_default().trim().to_owned();
            (
                PathBuf::new(),
                None,
                Some(TriggerTarget::Bot { bot_id, prompt }),
            )
        }
        "workflow" => {
            let raw_path = req
                .path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(raw_path) = raw_path else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "workflow trigger requires `path`",
                );
            };
            let resolved_path = match resolve_workflow_target(raw_path, &default_cwd) {
                Ok(d) => std::fs::canonicalize(&d.path).unwrap_or(d.path),
                Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
            };
            let cwd = req
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| existing.as_ref().and_then(|e| e.cwd.clone()))
                .or(Some(default_cwd));
            (
                resolved_path.clone(),
                cwd.clone(),
                Some(TriggerTarget::Workflow {
                    path: resolved_path,
                    cwd,
                }),
            )
        }
        other => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid target_kind `{other}` (expected `bot` or `workflow`)"),
            );
        }
    };

    let schedule = req
        .schedule
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref cron) = schedule
        && let Err(err) = CronExpr::parse(cron)
    {
        return json_err(StatusCode::BAD_REQUEST, err);
    }

    let fire_at_unix = match (req.fire_at_unix, req.delay_secs) {
        (Some(ts), _) => Some(ts),
        (None, Some(delay)) if delay > 0 => {
            Some(workbench_proto::now_unix_secs().saturating_add(delay as i64))
        }
        _ => None,
    };

    let concurrency = match req.concurrency.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match ConcurrencyPolicy::parse_str(raw) {
            Ok(c) => c,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        },
        _ => ConcurrencyPolicy::Skip,
    };

    let missed_trigger = match req
        .missed_trigger
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("skip") => MissedTriggerPolicy::Skip,
        Some("catch_up_once") => MissedTriggerPolicy::CatchUpOnce,
        Some(other) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid missed_trigger `{other}` (expected `skip` or `catch_up_once`)"),
            );
        }
    };

    let max_policy = match req
        .max_policy
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(ref mp) if matches!(mp.as_str(), "plan" | "ask" | "auto") => Some(mp.clone()),
        Some(other) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid max_policy `{other}` (expected `plan`, `ask`, or `auto`)"),
            );
        }
    };

    let mut returned_secret: Option<String> = None;
    let webhook = if req.clear_webhook {
        None
    } else if let Some(raw_slug) = req
        .webhook_slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let slug = match validate_webhook_slug(raw_slug) {
            Ok(s) => s,
            Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
        };
        let slug_taken = cfg.workflows.iter().any(|(other_name, other_entry)| {
            other_name != &name
                && other_entry
                    .webhook
                    .as_ref()
                    .is_some_and(|w| w.slug.eq_ignore_ascii_case(&slug))
        });
        if slug_taken {
            return json_err(
                StatusCode::CONFLICT,
                format!("webhook slug `{slug}` is already used by another trigger"),
            );
        }
        let secret = if req.rotate_webhook_secret {
            let s = generate_webhook_secret();
            returned_secret = Some(s.clone());
            s
        } else if let Some(explicit) = req
            .webhook_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            returned_secret = Some(explicit.to_owned());
            explicit.to_owned()
        } else if let Some(prev) = existing.as_ref().and_then(|e| e.webhook.as_ref()) {
            prev.secret.clone()
        } else {
            let s = generate_webhook_secret();
            returned_secret = Some(s.clone());
            s
        };
        Some(WebhookTriggerSpec { slug, secret })
    } else {
        None
    };

    let clean_hive_allow: Vec<String> = req
        .hive_allow
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let hive = if !clean_hive_allow.is_empty() {
        Some(HiveTriggerSpec {
            allow: clean_hive_allow,
            max_policy: max_policy.clone(),
        })
    } else {
        None
    };

    let store_trigger = match req
        .store_namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_ns) => {
            let namespace = match validate_store_namespace(raw_ns) {
                Ok(n) => n,
                Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
            };
            let key_prefix = match req.store_key_prefix.as_deref() {
                Some(raw_pfx) => match validate_store_key_prefix(raw_pfx) {
                    Ok(p) => p,
                    Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
                },
                None => None,
            };
            Some(StoreTriggerSpec {
                namespace,
                key_prefix,
                include_deletes: req.store_include_deletes,
                allow_self_trigger: req.store_allow_self,
            })
        }
        None => None,
    };

    let entry = WorkflowTriggerEntry {
        path: wf_path,
        cwd: wf_cwd,
        target,
        enabled: req.enabled,
        schedule,
        fire_at_unix,
        fired_at_unix: None,
        concurrency,
        missed_trigger,
        webhook,
        hive,
        store: store_trigger,
        default_inputs: existing
            .as_ref()
            .map(|e| e.default_inputs.clone())
            .unwrap_or_default(),
        max_policy,
    };
    cfg.workflows.insert(name.clone(), entry.clone());
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    Json(serde_json::json!({
        "ok": true,
        "name": name,
        "trigger": format_unified_trigger_redacted(&name, &entry),
        "webhook_secret": returned_secret,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ToggleTriggerRequest {
    name: String,
    enabled: bool,
}

/// Enable or disable any centralized trigger (`POST /api/triggers/toggle`, LocalAdmin only).
pub(super) async fn api_toggle_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ToggleTriggerRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "triggers may only be toggled by the local human administrator",
        );
    }
    let name = req.name.trim();
    let cfg_path = default_triggers_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let Some(entry) = cfg.workflows.get_mut(name) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("trigger `{name}` not found"),
        );
    };
    entry.enabled = req.enabled;
    if req.enabled && entry.fire_at_unix.is_some() {
        entry.fired_at_unix = None;
    }
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    Json(serde_json::json!({
        "ok": true,
        "name": name,
        "enabled": req.enabled,
    }))
    .into_response()
}

/// Remove a centralized trigger (`DELETE /api/triggers/{name}`, LocalAdmin only).
pub(super) async fn api_delete_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_name): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (_, is_remote) = verified_audit_caller(&state, &headers);
    if is_remote || headers.contains_key("x-anix-agent-caller") {
        return json_err(
            StatusCode::FORBIDDEN,
            "triggers may only be removed by the local human administrator",
        );
    }
    let name = raw_name.trim();
    let cfg_path = default_triggers_config_path();
    let mut cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    if cfg.workflows.remove(name).is_none() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("trigger `{name}` not found"),
        );
    }
    if let Err(err) = save_workflows_config(&cfg_path, &cfg) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    Json(serde_json::json!({
        "ok": true,
        "name": name,
        "removed": true,
    }))
    .into_response()
}

/// Shared inbound Webhook handler (`POST /api/hooks/{slug}` and `/api/workflows/hooks/{slug}`).
/// Authenticates via constant-time shared secret or `X-Hub-Signature-256` HMAC-SHA256 and routes
/// cleanly to either a Workflow script or an Always-On Bot Maildir inbox.
pub(super) async fn api_unified_webhook(
    Path(raw_slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let slug = raw_slug.trim().to_ascii_lowercase();
    let cfg_path = default_triggers_config_path();
    let cfg = match load_workflows_config(&cfg_path) {
        Ok(c) => c,
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let matched = cfg.workflows.iter().find(|(_, entry)| {
        entry.enabled
            && entry
                .webhook
                .as_ref()
                .is_some_and(|w| w.slug.eq_ignore_ascii_case(&slug))
    });
    let Some((trig_name, entry)) = matched else {
        return json_err(StatusCode::NOT_FOUND, "webhook not found");
    };
    let Some(ref wh) = entry.webhook else {
        return json_err(StatusCode::NOT_FOUND, "webhook not found");
    };

    let bearer_or_hdr = headers
        .get("x-anix-webhook-secret")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|raw| {
                    raw.strip_prefix("Bearer ")
                        .or_else(|| raw.strip_prefix("bearer "))
                })
        });
    let hub_sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());

    if !verify_webhook_auth(&wh.secret, bearer_or_hdr, hub_sig, &body) {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "invalid webhook secret or signature",
        );
    }

    let delivery_id = [
        "x-anix-delivery",
        "x-github-delivery",
        "x-gitea-delivery",
        "idempotency-key",
    ]
    .iter()
    .find_map(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    let dedup_key = delivery_id.map(|d| format!("webhook:{slug}:{d}"));

    let store = RunStore::open_default();
    match dispatch_trigger_entry(
        &store,
        trig_name,
        entry,
        "webhook",
        BTreeMap::new(),
        Some(body.to_vec()),
        None,
        dedup_key.as_deref(),
        entry.max_policy.clone(),
    ) {
        Ok(outcome) => (outcome.http_status(), Json(outcome.to_json(trig_name))).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}
