//! Unified Event Trigger Bus (`cron` | `once` | `webhook` | `store` | `hive`) routing
//! deterministically to either a durable `Workflow` script or a first-class Always-On `Bot`.
//!
//! Single source of truth: `~/.config/anix/workflows.toml` (or `triggers.toml` when present),
//! shared by `GET/PUT/DELETE /api/triggers*`, `POST /api/hooks/{slug}`, and legacy `/api/workflows/*`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use anix_workflow::config::{
    ConcurrencyPolicy, CronExpr, HiveTriggerSpec, MissedTriggerPolicy, StoreTriggerSpec,
    TriggerTarget, WebhookTriggerSpec, WorkflowTriggerEntry, default_triggers_config_path,
    generate_webhook_secret, load_workflows_config, save_workflows_config,
    validate_store_debounce, validate_store_key_prefix, validate_store_namespace,
    validate_webhook_slug, verify_webhook_auth,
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
use workbench_core::bots::{
    BotEnvelope, BotEventKind, BotEventTrust, BotStore, BotTimerAction, validate_bot_id,
};

use super::authz::{require_admin, resolve_principal};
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
    BotSay {
        bot_id: String,
        message_id: Option<String>,
        delivered: bool,
        deduplicated: bool,
        skipped_reason: Option<String>,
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
            Self::BotSay {
                bot_id,
                message_id,
                delivered,
                deduplicated,
                skipped_reason,
            } => serde_json::json!({
                "ok": true,
                "trigger": trigger_name,
                "target_kind": "bot_say",
                "bot_id": bot_id,
                "message_id": message_id,
                "status": if *deduplicated { "deduplicated" } else if *delivered { "delivered" } else { "skipped" },
                "delivered": delivered,
                "deduplicated": deduplicated,
                "skipped_reason": skipped_reason,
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
            Self::BotSay { .. } => StatusCode::OK,
        }
    }
}

/// Dispatch a centralized trigger entry (`cron`, `once`, `webhook`, `store`, `hive`) to its
/// target (`Workflow` script, Always-On `Bot` wakeup, or zero-LLM `BotSay` direct delivery).
#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_trigger_entry(
    state: Option<&AppState>,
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
        TriggerTarget::BotSay {
            bot_id,
            text,
            file,
            title,
            level,
            goal_id,
            silent,
            if_goal_open,
        } => {
            let clean_bot = validate_bot_id(&bot_id)?;
            let bot_store = BotStore::open_default();
            let bot = bot_store.load(&clean_bot)?;
            if !bot.enabled {
                return Ok(TriggerDispatchOutcome::BotSay {
                    bot_id: clean_bot,
                    message_id: None,
                    delivered: false,
                    deduplicated: false,
                    skipped_reason: Some("bot_disabled".to_owned()),
                });
            }
            if let Some(gid) = if_goal_open
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !super::bots::is_bot_goal_open(&bot_store, &clean_bot, gid)
            {
                return Ok(TriggerDispatchOutcome::BotSay {
                    bot_id: clean_bot,
                    message_id: None,
                    delivered: false,
                    deduplicated: false,
                    skipped_reason: Some(format!("goal_closed:{gid}")),
                });
            }
            if let Some(key) = dedup_scope_key.map(str::trim).filter(|s| !s.is_empty())
                && !bot_store.check_and_record_dedup_key(&clean_bot, key)
            {
                return Ok(TriggerDispatchOutcome::BotSay {
                    bot_id: clean_bot,
                    message_id: None,
                    delivered: false,
                    deduplicated: true,
                    skipped_reason: None,
                });
            }

            let resolved_text = if let Some(ref fpath) = file {
                match super::bots::resolve_deterministic_say_file(
                    &bot,
                    &fpath.to_string_lossy(),
                ) {
                    Ok(content) => content,
                    Err(reason) => {
                        eprintln!(
                            "warn: trigger `{trigger_name}` BotSay file skipped for `{clean_bot}`: {reason}"
                        );
                        return Ok(TriggerDispatchOutcome::BotSay {
                            bot_id: clean_bot,
                            message_id: None,
                            delivered: false,
                            deduplicated: false,
                            skipped_reason: Some(reason),
                        });
                    }
                }
            } else {
                let cleaned = text.trim_end_matches(['\r', '\n']);
                if cleaned.trim().is_empty() {
                    return Ok(TriggerDispatchOutcome::BotSay {
                        bot_id: clean_bot,
                        message_id: None,
                        delivered: false,
                        deduplicated: false,
                        skipped_reason: Some("empty_text".to_owned()),
                    });
                }
                cleaned.to_owned()
            };

            if let Some(app_state) = state {
                let res = super::bots::deliver_bot_say_internal(
                    app_state,
                    &bot_store,
                    &bot,
                    &resolved_text,
                    title.as_deref(),
                    level.as_deref(),
                    goal_id.as_deref(),
                    silent,
                )?;
                Ok(TriggerDispatchOutcome::BotSay {
                    bot_id: clean_bot,
                    message_id: Some(res.message.id),
                    delivered: true,
                    deduplicated: false,
                    skipped_reason: None,
                })
            } else {
                // Fallback when invoked without `AppState` (e.g. standalone Hive callback):
                // enqueue a zero-LLM deterministic `Say` envelope so `run_bot_supervisor_loop`
                // executes `deliver_bot_say_internal` immediately with full timeline + SSE sync.
                let mut env = BotEnvelope::new(
                    clean_bot.clone(),
                    BotEventKind::Timer,
                    BotEventTrust::System,
                    format!("trigger:{trigger_name}"),
                    resolved_text.clone(),
                );
                env.action = BotTimerAction::Say {
                    text: resolved_text,
                    title,
                    level,
                    goal_id,
                    silent,
                    if_goal_open,
                    also_wake_prompt: None,
                };
                let _ = bot_store.enqueue_event(&env)?;
                super::bots::bot_supervisor_notify().notify_one();
                Ok(TriggerDispatchOutcome::BotSay {
                    bot_id: clean_bot,
                    message_id: Some(env.id),
                    delivered: true,
                    deduplicated: false,
                    skipped_reason: None,
                })
            }
        }
    }
}

/// Pending debounced PeerStore mutation batch for a single registered trigger.
#[derive(Debug, Clone)]
struct PendingStoreBatch {
    /// Latest record per `(ns, key)` (highest `ts_ms`, latest write wins on ties).
    by_key: BTreeMap<(String, String), workbench_core::peer_store::StoreRecord>,
    /// Total raw matching write events absorbed into this coalesced batch.
    event_count: u64,
    source: String,
    first_seen: Instant,
    last_seen: Instant,
    debounce_secs: u64,
    max_wait_secs: u64,
}

impl PendingStoreBatch {
    fn deadline(&self) -> Instant {
        let quiet_due = self.last_seen + Duration::from_secs(self.debounce_secs);
        let cap_due = self.first_seen + Duration::from_secs(self.max_wait_secs);
        quiet_due.min(cap_due)
    }

    fn is_due(&self, now: Instant) -> bool {
        now >= self.deadline()
    }

    fn absorb(
        &mut self,
        records: &[&workbench_core::peer_store::StoreRecord],
        source: &str,
        now: Instant,
        debounce_secs: u64,
        max_wait_secs: u64,
    ) {
        for r in records {
            let k = (r.ns.clone(), r.key.clone());
            let should_replace = self
                .by_key
                .get(&k)
                .is_none_or(|prev| r.ts_ms >= prev.ts_ms);
            if should_replace {
                self.by_key.insert(k, (*r).clone());
            }
            self.event_count = self.event_count.saturating_add(1);
        }
        self.source = source.to_owned();
        self.last_seen = now;
        self.debounce_secs = debounce_secs;
        self.max_wait_secs = max_wait_secs;
    }
}

fn store_debounce_buffer() -> &'static StdMutex<HashMap<String, PendingStoreBatch>> {
    static BUF: OnceLock<StdMutex<HashMap<String, PendingStoreBatch>>> = OnceLock::new();
    BUF.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn store_debounce_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

fn enqueue_store_debounce_batch(
    trig_name: &str,
    matched: &[&workbench_core::peer_store::StoreRecord],
    source: &str,
    debounce_secs: u64,
    max_wait_secs: u64,
    now: Instant,
) {
    if let Ok(mut map) = store_debounce_buffer().lock() {
        map.entry(trig_name.to_owned())
            .and_modify(|batch| {
                batch.absorb(matched, source, now, debounce_secs, max_wait_secs);
            })
            .or_insert_with(|| {
                let mut batch = PendingStoreBatch {
                    by_key: BTreeMap::new(),
                    event_count: 0,
                    source: source.to_owned(),
                    first_seen: now,
                    last_seen: now,
                    debounce_secs,
                    max_wait_secs,
                };
                batch.absorb(matched, source, now, debounce_secs, max_wait_secs);
                batch
            });
    }
    store_debounce_notify().notify_one();
}

fn next_store_debounce_sleep(now: Instant, default_max: Duration) -> Duration {
    let Ok(map) = store_debounce_buffer().lock() else {
        return default_max;
    };
    let mut min_wait = default_max;
    for batch in map.values() {
        let wait = batch.deadline().saturating_duration_since(now);
        if wait < min_wait {
            min_wait = wait;
        }
    }
    min_wait
}

/// Extract due (or all, when `force_all == true`) debounced batches at `now` and dispatch them
/// against the live trigger registry. Returns the number of batches dispatched.
pub(super) fn flush_due_store_debounce_batches_at(
    state: Option<&AppState>,
    now: Instant,
    force_all: bool,
) -> usize {
    let due: Vec<(String, PendingStoreBatch)> = {
        let Ok(mut map) = store_debounce_buffer().lock() else {
            return 0;
        };
        let keys: Vec<String> = map
            .iter()
            .filter(|(_, batch)| force_all || batch.is_due(now))
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter()
            .filter_map(|k| map.remove(&k).map(|b| (k, b)))
            .collect()
    };
    if due.is_empty() {
        return 0;
    }

    let cfg_path = default_triggers_config_path();
    let Ok(cfg) = load_workflows_config(&cfg_path) else {
        return 0;
    };
    let run_store = RunStore::open_default();
    let mut dispatched = 0usize;

    for (trig_name, batch) in due {
        let Some(entry) = cfg.workflows.get(&trig_name) else {
            continue;
        };
        if !entry.enabled {
            continue;
        }
        let Some(ref store_spec) = entry.store else {
            continue;
        };
        let matched: Vec<&workbench_core::peer_store::StoreRecord> = batch
            .by_key
            .values()
            .filter(|r| store_spec.matches(&r.ns, &r.key, r.deleted))
            .collect();
        if matched.is_empty() {
            continue;
        }
        if dispatch_store_trigger_batch(
            state,
            &run_store,
            &trig_name,
            entry,
            matched,
            &batch.source,
            batch.event_count,
            true,
        ) {
            dispatched += 1;
        }
    }
    dispatched
}

#[allow(clippy::too_many_arguments)]
fn dispatch_store_trigger_batch(
    state: Option<&AppState>,
    run_store: &RunStore,
    trig_name: &str,
    entry: &WorkflowTriggerEntry,
    mut matched: Vec<&workbench_core::peer_store::StoreRecord>,
    source: &str,
    coalesced_events: u64,
    debounced: bool,
) -> bool {
    if matched.is_empty() {
        return false;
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
    let batch_count = matched.len();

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
        "batch_count": batch_count,
        "coalesced_events": coalesced_events.max(batch_count as u64),
        "debounced": debounced,
        "records": matched,
    });
    let raw_bytes = serde_json::to_vec_pretty(&payload).ok();

    let mut extra_inputs = BTreeMap::new();
    extra_inputs.insert("store_namespace".to_owned(), primary.ns.clone());
    extra_inputs.insert("store_key".to_owned(), primary.key.clone());
    extra_inputs.insert("store_batch_count".to_owned(), batch_count.to_string());
    extra_inputs.insert(
        "store_coalesced_events".to_owned(),
        coalesced_events.max(batch_count as u64).to_string(),
    );
    extra_inputs.insert(
        "store_debounced".to_owned(),
        if debounced { "true" } else { "false" }.to_owned(),
    );

    dispatch_trigger_entry(
        state,
        run_store,
        trig_name,
        entry,
        "store",
        extra_inputs,
        raw_bytes,
        Some(primary.origin_node.clone()),
        Some(&dedup_key),
        entry.max_policy.clone(),
    )
    .is_ok()
}

/// Dedicated first-class Trigger Scheduler daemon loop (legacy signature without `AppState`).
pub async fn run_trigger_scheduler_loop(shutdown: Arc<AtomicBool>) {
    run_trigger_scheduler_loop_with_state(None, shutdown).await;
}

/// Dedicated first-class Trigger Scheduler daemon loop with full [`AppState`] so zero-LLM
/// `TriggerTarget::BotSay` deliveries write `messages.jsonl`, `timeline.jsonl`, SSE, and Outbox
/// notifications directly through `deliver_bot_say_internal`.
pub async fn run_trigger_scheduler_loop_with_state(
    state: Option<AppState>,
    shutdown: Arc<AtomicBool>,
) {
    let run_store = RunStore::open_default();
    let mut last_cron_minute: i64 = -1;

    while !shutdown.load(Ordering::Acquire) {
        let sleep_dur = next_store_debounce_sleep(Instant::now(), Duration::from_secs(2));
        if !sleep_dur.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(sleep_dur) => {}
                _ = store_debounce_notify().notified() => {}
            }
        }
        if shutdown.load(Ordering::Acquire) {
            let _ = flush_due_store_debounce_batches_at(state.as_ref(), Instant::now(), true);
            break;
        }

        let _ = flush_due_store_debounce_batches_at(state.as_ref(), Instant::now(), false);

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
                        state.as_ref(),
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
                    state.as_ref(),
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

/// Fire (or debounce-coalesce) any enabled `store` triggers configured in the centralized trigger
/// registry whose `(namespace, key_prefix, include_deletes)` filter matches newly persisted
/// `PeerStore` records.
pub(super) fn trigger_store_events_for_records(
    state: Option<&AppState>,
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
    let now = Instant::now();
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
        let matched: Vec<&workbench_core::peer_store::StoreRecord> = records
            .iter()
            .filter(|r| store_spec.matches(&r.ns, &r.key, r.deleted))
            .collect();
        if matched.is_empty() {
            continue;
        }
        if store_spec.debounce_secs > 0 {
            enqueue_store_debounce_batch(
                trig_name,
                &matched,
                source,
                store_spec.debounce_secs,
                store_spec.effective_max_wait_secs(),
                now,
            );
        } else {
            let raw_count = matched.len() as u64;
            let _ = dispatch_store_trigger_batch(
                state,
                &run_store,
                trig_name,
                entry,
                matched,
                source,
                raw_count,
                false,
            );
        }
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
        Ok(TriggerTarget::BotSay {
            bot_id,
            text,
            file,
            title,
            level,
            goal_id,
            silent,
            if_goal_open,
        }) => (
            "bot_say",
            serde_json::json!({
                "kind": "bot_say",
                "bot_id": bot_id,
                "text": text,
                "file": file,
                "title": title,
                "level": level,
                "goal_id": goal_id,
                "silent": silent,
                "if_goal_open": if_goal_open,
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
                let matches_target = match tf.as_str() {
                    "bot" => e.is_bot_target(),
                    "bot_say" => e.is_bot_say_target(),
                    "workflow" => !e.is_bot_target(),
                    _ => false,
                };
                if !matches_target {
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
                "action": tm.action,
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "run triggers manually") {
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
    let state_c = state.clone();
    let name_c = name.to_owned();
    let entry_c = entry.clone();
    match tokio::task::spawn_blocking(move || {
        dispatch_trigger_entry(
            Some(&state_c),
            &run_store,
            &name_c,
            &entry_c,
            "manual",
            BTreeMap::new(),
            None,
            None,
            None,
            entry_c.max_policy.clone(),
        )
    })
    .await
    {
        Ok(Ok(outcome)) => (outcome.http_status(), Json(outcome.to_json(name))).into_response(),
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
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
    /// Bot identifier (required for `bot` and `bot_say` targets).
    #[serde(default)]
    bot_id: Option<String>,
    /// Prompt text delivered when a `bot` trigger fires.
    #[serde(default)]
    prompt: Option<String>,
    /// Direct text message for `bot_say` targets.
    #[serde(default)]
    text: Option<String>,
    /// Optional workspace/absolute file path for `bot_say` targets.
    #[serde(default)]
    file: Option<String>,
    /// Optional Outbox/chat title for `bot_say` targets.
    #[serde(default)]
    title: Option<String>,
    /// Optional Outbox attention level (`ambient` | `digest` | `interrupt`) for `bot_say` targets.
    #[serde(default)]
    level: Option<String>,
    /// Optional linked goal ID for `bot_say` targets.
    #[serde(default)]
    goal_id: Option<String>,
    /// Suppress Outbox notification for `bot_say` targets.
    #[serde(default)]
    silent: bool,
    /// Optional condition: only deliver `bot_say` if this goal is still open.
    #[serde(default)]
    if_goal_open: Option<String>,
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
    store_debounce_secs: u64,
    #[serde(default)]
    store_max_wait_secs: u64,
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "configure triggers") {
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
        "bot_say" => {
            let raw_bot = req
                .bot_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| existing.as_ref().and_then(|e| e.bot_id()));
            let Some(raw_bot) = raw_bot else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "bot_say trigger requires `bot_id`",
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
            let text = req
                .text
                .or(req.prompt)
                .unwrap_or_default()
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            let file = req
                .file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            if text.trim().is_empty() && file.is_none() {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "bot_say trigger requires non-empty `text` or `file`",
                );
            }
            (
                PathBuf::new(),
                None,
                Some(TriggerTarget::BotSay {
                    bot_id,
                    text,
                    file,
                    title: req
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    level: req
                        .level
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    goal_id: req
                        .goal_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    silent: req.silent,
                    if_goal_open: req
                        .if_goal_open
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                }),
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
                format!("invalid target_kind `{other}` (expected `bot`, `bot_say`, or `workflow`)"),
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
            let (debounce_secs, max_wait_secs) =
                match validate_store_debounce(req.store_debounce_secs, req.store_max_wait_secs) {
                    Ok(v) => v,
                    Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
                };
            Some(StoreTriggerSpec {
                namespace,
                key_prefix,
                include_deletes: req.store_include_deletes,
                allow_self_trigger: req.store_allow_self,
                debounce_secs,
                max_wait_secs,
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "toggle triggers") {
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "delete triggers") {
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
    State(state): State<AppState>,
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
    let state_c = state.clone();
    let trig_name_c = trig_name.to_owned();
    let entry_c = entry.clone();
    let body_vec = body.to_vec();
    let dedup_c = dedup_key.clone();
    match tokio::task::spawn_blocking(move || {
        dispatch_trigger_entry(
            Some(&state_c),
            &store,
            &trig_name_c,
            &entry_c,
            "webhook",
            BTreeMap::new(),
            Some(body_vec),
            None,
            dedup_c.as_deref(),
            entry_c.max_policy.clone(),
        )
    })
    .await
    {
        Ok(Ok(outcome)) => (outcome.http_status(), Json(outcome.to_json(trig_name))).into_response(),
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::peer_store::StoreRecord;

    fn mk_rec(ns: &str, key: &str, ts_ms: u64, val: serde_json::Value) -> StoreRecord {
        StoreRecord {
            ns: ns.to_owned(),
            key: key.to_owned(),
            value: val,
            ts_ms,
            origin_node: "local-node".to_owned(),
            deleted: false,
        }
    }

    #[test]
    fn pending_store_batch_coalesces_by_key_and_respects_quiet_window_and_max_wait() {
        let t0 = Instant::now();
        let r1 = mk_rec("materials", "text/personal/inbox/a.md", 100, serde_json::json!({"v": 1}));
        let r2 = mk_rec("materials", "text/personal/inbox/b.md", 110, serde_json::json!({"v": 1}));
        let r3 = mk_rec("materials", "text/personal/inbox/a.md", 120, serde_json::json!({"v": 2}));

        let mut batch = PendingStoreBatch {
            by_key: BTreeMap::new(),
            event_count: 0,
            source: "http:put".into(),
            first_seen: t0,
            last_seen: t0,
            debounce_secs: 5,
            max_wait_secs: 12,
        };
        batch.absorb(&[&r1], "http:put", t0, 5, 12);
        assert!(!batch.is_due(t0 + Duration::from_secs(4)));
        assert!(batch.is_due(t0 + Duration::from_secs(5)));

        // Another write at t0+4s slides the quiet window out to t0+9s.
        batch.absorb(&[&r2], "http:put", t0 + Duration::from_secs(4), 5, 12);
        assert!(!batch.is_due(t0 + Duration::from_secs(8)));
        assert!(batch.is_due(t0 + Duration::from_secs(9)));

        // Sustained writes at t0+8s and t0+11s cannot starve past max_wait_secs (t0+12s).
        batch.absorb(&[&r3], "http:put", t0 + Duration::from_secs(8), 5, 12);
        assert!(!batch.is_due(t0 + Duration::from_secs(11)));
        assert!(batch.is_due(t0 + Duration::from_secs(12)));

        // Deduplicated by (ns, key) with latest ts_ms winning, while preserving raw event_count.
        assert_eq!(batch.by_key.len(), 2);
        assert_eq!(batch.event_count, 3);
        assert_eq!(
            batch.by_key[&("materials".into(), "text/personal/inbox/a.md".into())].value,
            serde_json::json!({"v": 2})
        );
    }
}
