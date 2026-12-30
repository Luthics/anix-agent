//! Reactive parent-ownership wakeup loop for delegated subagents ("whoever spawns a subagent
//! owns it"): formats approval/completion wakeups and delivers them back to the local or remote
//! parent session unless a synchronous waiter is already listening.

use super::*;

pub(super) fn format_parent_approval_wakeup(
    child_ref: &str,
    title: &str,
    goal_id: Option<&str>,
    approval: &workbench_proto::ApprovalSummary,
) -> String {
    let goal_line = goal_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|g| format!("- goal_id: {g}\n"))
        .unwrap_or_default();
    format!(
        "[Subagent Approval Required]\n\
         - child_id: {child_ref}\n\
         {goal_line}\
         - title: {title}\n\
         - approval_id: {}\n\
         - cwd: {}\n\
         - command: {}\n\n\
         Review this command against your delegated task scope. Call `anix` MCP `approve(id=\"{child_ref}\", approval_id=\"{}\", action=\"allow_once\"|\"allow_always_session\"|\"deny\", reason=...)` to resolve it, or ask the user in your own reply if human confirmation is needed.",
        approval.approval_id, approval.cwd, approval.cmd, approval.approval_id
    )
}

pub(super) fn format_parent_completion_wakeup(child_ref: &str, snap: &serde_json::Value) -> String {
    let title = snap
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(child_ref);
    let status = snap
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("done");
    let turns = snap
        .get("turns")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let goal_line = snap
        .get("goal_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|g| format!("- goal_id: {g}\n"))
        .unwrap_or_default();
    let mut msg = format!(
        "[Subagent Turn Completed]\n\
         - child_id: {child_ref}\n\
         {goal_line}\
         - title: {title}\n\
         - status: {status}\n\
         - turns: {turns}\n"
    );
    if let Some(branch) = snap
        .get("branch")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msg.push_str(&format!("- branch: {branch}\n"));
    }
    if let Some(diffstat) = snap
        .get("diffstat")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msg.push_str(&format!("- diffstat:\n{diffstat}\n"));
    }
    if let Some(summary) = snap
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        msg.push_str(&format!("\nLatest reply:\n{summary}\n"));
    }
    msg.push_str(&format!(
        "\n(If the subagent asked a clarifying question or needs follow-up, answer it via `anix` MCP `send(id=\"{child_ref}\", message=\"...\")`.)"
    ));
    msg
}

/// Extract the monotonic persisted `completion_seq` from a child delegation status snapshot.
pub(super) fn remote_completion_seq(snap: &serde_json::Value) -> u64 {
    snap.get("completion_seq")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

pub(super) async fn deliver_local_parent_wakeup(
    state: AppState,
    parent_session_id: String,
    parent_bot_id: Option<String>,
    origin: workbench_proto::PromptOrigin,
    text: String,
) -> Result<(), String> {
    let eng = state.engine.clone();
    // Cross-rollover Bot routing: if the parent is an Always-On Bot (`parent_bot_id` or parent
    // session `source == "bot:<id>"`), route through the Bot Front Door (`deliver_bot_send_in_store`)
    // so completion/approval wakeups ALWAYS land on the Bot's latest active session even after
    // one or more session rollovers!
    let resolved_bot_id = parent_bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let (_, meta) = eng.session_meta_on_disk_or_open(&parent_session_id)?;
            meta.source
                .as_deref()
                .and_then(|src| src.trim().strip_prefix("bot:"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    if let Some(bot_id) = resolved_bot_id {
        let store = workbench_core::bots::BotStore::open_default();
        if store.load(&bot_id).is_ok() {
            let resp = deliver_bot_send_in_store(
                state,
                store,
                HeaderMap::new(),
                hive_auth::Principal::LocalOwner,
                bot_id,
                BotSendRequest {
                    target: None,
                    node: None,
                    text,
                    from_session: None,
                    delivery: Some(workbench_proto::PromptDelivery::Steer),
                    wait_s: Some(0),
                    message_id: None,
                    dedup_key: None,
                    intent: Some(workbench_proto::AgentMessageIntent::Notice),
                    in_reply_to: None,
                    hop: 0,
                    source: Some("subagent:wakeup".to_owned()),
                },
            )
            .await;
            return if resp.status().is_success() {
                Ok(())
            } else {
                Err(format!(
                    "bot parent wakeup delivery failed with HTTP {}",
                    resp.status()
                ))
            };
        }
    }

    tokio::task::spawn_blocking(move || {
        eng.submit_prompt(
            workbench_host::PromptSubmission {
                session_id: parent_session_id,
                worker_id: Some("main".to_owned()),
                text,
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: workbench_proto::PromptDelivery::Steer,
                message_id: None,
                visual_ui: None,
            },
            origin,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Decide whether a delegated subagent idle transition should emit `[Subagent Turn Completed]`
/// and return the new deduplication key when it should.
///
/// Guards against two noisy false-positive broadcasts:
/// 1. User-cancelled / `SIGINT` turns (`last_exit_code == 130` or `-2`) must not wake the parent.
/// 2. Re-emitting the previous turn's stale reply when a subsequent turn produced no new assistant
///    message (deduplicated by `(status, summary_id, summary)` rather than raw turn count).
pub(super) fn completion_wakeup_dedup_key(
    snap: &serde_json::Value,
    last_notified: Option<&(String, String)>,
) -> Option<(String, String)> {
    let last_exit = snap
        .get("last_exit_code")
        .and_then(serde_json::Value::as_i64);
    if matches!(last_exit, Some(130) | Some(-2)) {
        return None;
    }
    let turns = snap
        .get("turns")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let status = snap
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("done");
    let summary_str = snap
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let summary_id = snap
        .get("summary_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if turns == 0 && summary_str.is_empty() {
        return None;
    }
    // For normal completions without a new assistant reply, do not re-broadcast the previous turn.
    let key = if status == "error" {
        (format!("error:{turns}"), summary_str)
    } else {
        (summary_id.unwrap_or_else(|| status.to_owned()), summary_str)
    };
    if last_notified == Some(&key) {
        return None;
    }
    Some(key)
}

/// Record that a synchronous waiter (`/delegate`, `/send?wait_s`, or `/wait`) has already
/// delivered this completed turn snapshot directly to the parent, closing the race where the
/// `WaiterGuard` drops milliseconds before `run_delegated_parent_wakeup_loop` reads `WorkersUpdated`.
pub(super) fn record_delivered_completion_wakeup(
    delivered: &Arc<StdMutex<HashMap<String, (String, String)>>>,
    session_id: &str,
    snap: &serde_json::Value,
) {
    let status = snap
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("running");
    let has_pending_approval = snap
        .get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if status == "running" || has_pending_approval {
        return;
    }
    let Some(key) = completion_wakeup_dedup_key(snap, None) else {
        return;
    };
    if let Ok(mut guard) = delivered.lock() {
        if guard.len() > 2048 {
            guard.clear();
        }
        guard.insert(session_id.to_owned(), key);
    }
}

/// Daemon background watcher implementing reactive parent ownership for **local** delegated
/// subagents: automatically wakes up the local parent session whenever a local child requests
/// approval or finishes a turn, unless the parent is already synchronously blocking inside
/// `/wait` / `/delegate` / `/send?wait_s`.
///
/// Remote children (`parent_node` points to another Hive node) are intentionally skipped here:
/// their owning Admin parent observes them via pull-based [`run_remote_subagent_pull_loop`]
/// (`Admin -> Worker` `GET /status`) so controlled `role=worker` nodes require zero outbound
/// `workbench:write` permission.
pub async fn run_delegated_parent_wakeup_loop(state: AppState, stop: Arc<AtomicBool>) {
    let mut rx = state.engine.subscribe_events();
    let mut was_busy: HashMap<String, bool> = state
        .engine
        .list_sessions()
        .into_iter()
        .map(|s| (s.id, s.is_busy))
        .collect();
    let notified_approvals: Arc<StdMutex<HashSet<String>>> =
        Arc::new(StdMutex::new(HashSet::new()));

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let ev = match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Ok((_, ev))) => ev,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => continue,
        };

        match ev {
            ServerEvent::Snapshot { snapshot } => {
                let busy = snapshot.workers.iter().any(|w| w.busy);
                was_busy.insert(snapshot.session_id.clone(), busy);
            }
            ServerEvent::ApprovalResolved { approval_id, .. } => {
                if let Ok(mut g) = notified_approvals.lock() {
                    g.remove(&approval_id);
                }
            }
            ServerEvent::ApprovalRequested {
                session_id,
                approval,
                ..
            } => {
                let already_notified = notified_approvals
                    .lock()
                    .map(|g| g.contains(&approval.approval_id))
                    .unwrap_or(false);
                if already_notified {
                    continue;
                }
                let eng = state.engine.clone();
                let sid = session_id.clone();
                let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid)).await
                else {
                    continue;
                };
                if has_active_waiter(&state.active_waiters, &session_id) {
                    continue;
                }
                let Some(parent_sid) = snap
                    .get("parent_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let is_remote_parent = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .is_some_and(|n| {
                        !n.is_empty() && !n.eq_ignore_ascii_case("local") && local_node != Some(n)
                    });
                if is_remote_parent {
                    // Remote parent owns pull watching via Admin -> Worker `GET /status`.
                    continue;
                }
                let title = snap
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&session_id);
                let goal_id = snap
                    .get("goal_id")
                    .and_then(serde_json::Value::as_str);
                let parent_bot_id = snap
                    .get("parent_bot_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let msg = format_parent_approval_wakeup(&session_id, title, goal_id, &approval);
                let origin = workbench_proto::PromptOrigin::Subagent {
                    node_id: None,
                    session_id: session_id.clone(),
                    event: workbench_proto::SubagentEvent::ApprovalRequired,
                };
                let st_send = state.clone();
                let notified_ref = Arc::clone(&notified_approvals);
                let apr_id = approval.approval_id.clone();
                tokio::spawn(async move {
                    if deliver_local_parent_wakeup(st_send, parent_sid, parent_bot_id, origin, msg)
                        .await
                        .is_ok()
                        && let Ok(mut g) = notified_ref.lock()
                    {
                        if g.len() > 2048 {
                            g.clear();
                        }
                        g.insert(apr_id);
                    }
                });
            }
            ServerEvent::WorkersUpdated {
                session_id,
                workers,
                ..
            } => {
                let now_busy = workers.iter().any(|w| w.busy);
                let prev_busy = was_busy
                    .insert(session_id.clone(), now_busy)
                    .unwrap_or(false);
                if !(prev_busy && !now_busy) {
                    continue;
                }
                let eng = state.engine.clone();
                let sid = session_id.clone();
                let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid)).await
                else {
                    continue;
                };
                if has_active_waiter(&state.active_waiters, &session_id) {
                    continue;
                }
                if snap
                    .get("has_pending_approval")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let Some(parent_sid) = snap
                    .get("parent_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let is_remote_parent = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .is_some_and(|n| {
                        !n.is_empty() && !n.eq_ignore_ascii_case("local") && local_node != Some(n)
                    });
                if is_remote_parent {
                    // Remote parent owns pull watching via Admin -> Worker `GET /status`.
                    continue;
                }
                let Some(dedup_key) = ({
                    let Ok(guard) = state.delivered_wakeup_keys.lock() else {
                        continue;
                    };
                    completion_wakeup_dedup_key(&snap, guard.get(&session_id))
                }) else {
                    continue;
                };
                let parent_bot_id = snap
                    .get("parent_bot_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let msg = format_parent_completion_wakeup(&session_id, &snap);
                let origin = workbench_proto::PromptOrigin::Subagent {
                    node_id: None,
                    session_id: session_id.clone(),
                    event: workbench_proto::SubagentEvent::Completed,
                };
                let st_send = state.clone();
                let child_sid = session_id.clone();
                tokio::spawn(async move {
                    if deliver_local_parent_wakeup(
                        st_send.clone(),
                        parent_sid,
                        parent_bot_id,
                        origin,
                        msg,
                    )
                        .await
                        .is_ok()
                        && let Ok(mut guard) = st_send.delivered_wakeup_keys.lock()
                    {
                        if guard.len() > 2048 {
                            guard.clear();
                        }
                        guard.insert(child_sid, dedup_key);
                    }
                });
            }
            _ => {}
        }
    }
}

/// Parent-side pull watcher (`Admin -> Worker` `GET /api/sessions/{child}/status`) for remote
/// delegated subagents persisted in parent `SessionMeta::remote_children`.
///
/// Works cleanly over both Direct PQ HTTP and Blind-E2E Relay, survives parent/worker restarts,
/// and lets controlled `role=worker` nodes deliver approvals and completions with zero outbound
/// `workbench:write` privileges.
pub async fn run_remote_subagent_pull_loop(state: AppState, stop: Arc<AtomicBool>) {
    let mut backoff: HashMap<(String, String), (Instant, u32)> = HashMap::new();
    let mut last_disk_scan: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let Some(ref hive) = state.hive else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };

        let should_scan_disk =
            last_disk_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
        if should_scan_disk {
            last_disk_scan = Some(Instant::now());
        }
        let eng = state.engine.clone();
        let tracked =
            tokio::task::spawn_blocking(move || eng.list_active_remote_children(should_scan_disk))
                .await
                .unwrap_or_default();

        if tracked.is_empty() {
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        }

        for (parent_sid, child) in tracked {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let key = (child.node_id.clone(), child.session_id.clone());
            let waiter_key = format!("{}:{}", child.node_id, child.session_id);
            if has_active_waiter(&state.active_waiters, &waiter_key) {
                continue;
            }
            if let Some((next_at, _)) = backoff.get(&key)
                && Instant::now() < *next_at
            {
                continue;
            }

            let api_path = format!("api/sessions/{}/status", child.session_id);
            match call_internal_json_on_remote_node(hive, &child.node_id, "GET", &api_path, &[])
                .await
            {
                Ok(bytes) => {
                    backoff.remove(&key);
                    let Ok(snap) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                        continue;
                    };
                    // If the child was detached from this parent on the worker, stop watching.
                    let remote_parent = snap
                        .get("parent_session_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if remote_parent != Some(parent_sid.as_str()) {
                        let eng_unreg = state.engine.clone();
                        let n = child.node_id.clone();
                        let s = child.session_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            eng_unreg.unregister_remote_child(&n, &s);
                        })
                        .await;
                        continue;
                    }

                    let child_ref = format!("{}:{}", child.node_id, child.session_id);
                    let title = snap
                        .get("title")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(&child_ref);
                    let has_pending_approval = snap
                        .get("has_pending_approval")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);

                    if has_pending_approval {
                        if let Some(first_apr) = snap
                            .get("pending_approvals")
                            .and_then(serde_json::Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(|v| {
                                serde_json::from_value::<workbench_proto::ApprovalSummary>(
                                    v.clone(),
                                )
                                .ok()
                            })
                            && child.last_approval_id.as_deref()
                                != Some(first_apr.approval_id.as_str())
                        {
                            let goal_id = snap.get("goal_id").and_then(serde_json::Value::as_str);
                            let parent_bot_id = snap
                                .get("parent_bot_id")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            let msg = format_parent_approval_wakeup(
                                &child_ref,
                                title,
                                goal_id,
                                &first_apr,
                            );
                            let origin = workbench_proto::PromptOrigin::Subagent {
                                node_id: Some(child.node_id.clone()),
                                session_id: child.session_id.clone(),
                                event: workbench_proto::SubagentEvent::ApprovalRequired,
                            };
                            if deliver_local_parent_wakeup(
                                state.clone(),
                                parent_sid.clone(),
                                parent_bot_id,
                                origin,
                                msg,
                            )
                            .await
                            .is_ok()
                            {
                                let eng_adv = state.engine.clone();
                                let p = parent_sid.clone();
                                let n = child.node_id.clone();
                                let s = child.session_id.clone();
                                let apr_id = first_apr.approval_id.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    eng_adv.advance_remote_child_progress(
                                        &p,
                                        &n,
                                        &s,
                                        None,
                                        Some(Some(apr_id)),
                                        Some(false),
                                    );
                                })
                                .await;
                            }
                        }
                        continue;
                    }

                    let status = snap
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("running");
                    if status == "running" {
                        continue;
                    }

                    let last_exit = snap
                        .get("last_exit_code")
                        .and_then(serde_json::Value::as_i64);
                    if matches!(last_exit, Some(130) | Some(-2)) {
                        let eng_adv = state.engine.clone();
                        let p = parent_sid.clone();
                        let n = child.node_id.clone();
                        let s = child.session_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            eng_adv.advance_remote_child_progress(
                                &p,
                                &n,
                                &s,
                                None,
                                None,
                                Some(false),
                            );
                        })
                        .await;
                        continue;
                    }

                    let seq = remote_completion_seq(&snap);
                    if seq > child.last_completion_seq {
                        let parent_bot_id = snap
                            .get("parent_bot_id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        let msg = format_parent_completion_wakeup(&child_ref, &snap);
                        let origin = workbench_proto::PromptOrigin::Subagent {
                            node_id: Some(child.node_id.clone()),
                            session_id: child.session_id.clone(),
                            event: workbench_proto::SubagentEvent::Completed,
                        };
                        if deliver_local_parent_wakeup(
                            state.clone(),
                            parent_sid.clone(),
                            parent_bot_id,
                            origin,
                            msg,
                        )
                        .await
                        .is_ok()
                        {
                            let eng_adv = state.engine.clone();
                            let p = parent_sid.clone();
                            let n = child.node_id.clone();
                            let s = child.session_id.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                eng_adv.advance_remote_child_progress(
                                    &p,
                                    &n,
                                    &s,
                                    Some(seq),
                                    Some(None),
                                    Some(false),
                                );
                            })
                            .await;
                        }
                    } else if seq > 0 {
                        let eng_adv = state.engine.clone();
                        let p = parent_sid.clone();
                        let n = child.node_id.clone();
                        let s = child.session_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            eng_adv.advance_remote_child_progress(
                                &p,
                                &n,
                                &s,
                                None,
                                None,
                                Some(false),
                            );
                        })
                        .await;
                    }
                }
                Err(err) => {
                    if err.starts_with("HTTP 404:") {
                        backoff.remove(&key);
                        let eng_unreg = state.engine.clone();
                        let n = child.node_id.clone();
                        let s = child.session_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            eng_unreg.unregister_remote_child(&n, &s);
                        })
                        .await;
                    } else {
                        let prev_attempts = backoff.get(&key).map(|(_, a)| *a).unwrap_or(0);
                        let next_attempts = prev_attempts.saturating_add(1).min(5);
                        let delay_secs = (3u64 << next_attempts.min(3)).min(30);
                        backoff.insert(
                            key,
                            (
                                Instant::now() + Duration::from_secs(delay_secs),
                                next_attempts,
                            ),
                        );
                    }
                }
            }
        }

        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteSessionLifecycleOp {
    Send,
    Wait,
    Approve,
    Detach,
    Cancel,
    Delete,
}

pub(super) fn parse_remote_session_lifecycle_op<'a>(
    method: &hyper::Method,
    clean_rest: &'a str,
) -> Option<(&'a str, RemoteSessionLifecycleOp)> {
    let tail = clean_rest.strip_prefix("api/sessions/")?;
    if *method == hyper::Method::DELETE && !tail.is_empty() && !tail.contains('/') {
        return Some((tail, RemoteSessionLifecycleOp::Delete));
    }
    if *method != hyper::Method::POST {
        return None;
    }
    let (sid, action) = tail.split_once('/')?;
    if sid.is_empty() || action.contains('/') {
        return None;
    }
    let op = match action {
        "send" => RemoteSessionLifecycleOp::Send,
        "wait" => RemoteSessionLifecycleOp::Wait,
        "approve" => RemoteSessionLifecycleOp::Approve,
        "detach" => RemoteSessionLifecycleOp::Detach,
        "cancel" => RemoteSessionLifecycleOp::Cancel,
        _ => return None,
    };
    Some((sid, op))
}

pub(super) async fn handle_proxied_remote_delegate(
    state: &AppState,
    hive: &HiveWebState,
    node_id: &str,
    body: Body,
) -> Response {
    let body_bytes = match axum::body::to_bytes(body, 2 * 1024 * 1024).await {
        Ok(b) => b.to_vec(),
        Err(err) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("delegate payload too large: {err}")
                })),
            )
                .into_response();
        }
    };
    let mut req_val: serde_json::Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("invalid delegate JSON: {err}")
                })),
            )
                .into_response();
        }
    };
    let parent_sid = req_val
        .get("parent_session_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let requested_wait_s = req_val
        .get("wait_s")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(45)
        .clamp(0, 120);

    // Return immediately from remote creation (`wait_s: 0`) so the parent persists
    // `RemoteChildRef` immediately without risking a 30s Relay timeout or a
    // create-before-register crash window.
    if let Some(obj) = req_val.as_object_mut() {
        obj.insert("wait_s".to_owned(), serde_json::json!(0));
    }
    let create_bytes = match serde_json::to_vec(&req_val) {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let created_bytes = match call_internal_json_on_remote_node(
        hive,
        node_id,
        "POST",
        "api/sessions/delegate",
        &create_bytes,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            let status = if err.starts_with("HTTP 400:") {
                StatusCode::BAD_REQUEST
            } else if err.starts_with("HTTP 403:") {
                StatusCode::FORBIDDEN
            } else if err.starts_with("HTTP 404:") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_GATEWAY
            };
            return (
                status,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };

    let mut snap: serde_json::Value = match serde_json::from_slice(&created_bytes) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("invalid remote delegate response: {err}")
                })),
            )
                .into_response();
        }
    };
    let Some(child_sid) = snap
        .get("id")
        .or_else(|| snap.get("session_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Json(snap).into_response();
    };

    let is_settled = |v: &serde_json::Value| -> bool {
        let status = v
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("running");
        let has_apr = v
            .get("has_pending_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        status != "running" && !has_apr
    };

    let initially_settled = is_settled(&snap);
    if let Some(ref pid) = parent_sid {
        let eng = state.engine.clone();
        let pid_c = pid.clone();
        let nid_c = node_id.to_owned();
        let csid_c = child_sid.clone();
        let init_seq = if initially_settled {
            remote_completion_seq(&snap)
        } else {
            0
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _ =
                eng.register_remote_child(&pid_c, &nid_c, &csid_c, init_seq, !initially_settled);
        })
        .await;
    }

    if requested_wait_s > 0 && !initially_settled {
        let waiter_key = format!("{node_id}:{child_sid}");
        let _waiter = WaiterGuard::enter(&state.active_waiters, &waiter_key);
        let deadline = Instant::now() + Duration::from_secs(requested_wait_s);
        let status_path = format!("api/sessions/{child_sid}/status");
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(remaining.min(Duration::from_secs(1))).await;
            let Ok(bytes) =
                call_internal_json_on_remote_node(hive, node_id, "GET", &status_path, &[]).await
            else {
                continue;
            };
            let Ok(latest) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                continue;
            };
            snap = latest;
            let status = snap
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("running");
            let has_apr = snap
                .get("has_pending_approval")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if status != "running" || has_apr {
                if status != "running" && !has_apr {
                    let eng = state.engine.clone();
                    let nid_c = node_id.to_owned();
                    let csid_c = child_sid.clone();
                    let seq = remote_completion_seq(&snap);
                    let _ = tokio::task::spawn_blocking(move || {
                        eng.mark_remote_child_consumed(&nid_c, &csid_c, seq, false);
                    })
                    .await;
                }
                break;
            }
        }
    }

    if let Some(obj) = snap.as_object_mut() {
        obj.insert("ok".to_owned(), serde_json::json!(true));
    }
    Json(snap).into_response()
}

pub(super) async fn apply_remote_session_lifecycle_after_response(
    state: &AppState,
    node_id: &str,
    child_sid: &str,
    op: RemoteSessionLifecycleOp,
    resp: Response,
) -> Response {
    if !resp.status().is_success() {
        return resp;
    }
    match op {
        RemoteSessionLifecycleOp::Approve => {
            let eng = state.engine.clone();
            let n = node_id.to_owned();
            let s = child_sid.to_owned();
            let _ = tokio::task::spawn_blocking(move || eng.reactivate_remote_child(&n, &s)).await;
            resp
        }
        RemoteSessionLifecycleOp::Detach | RemoteSessionLifecycleOp::Delete => {
            let eng = state.engine.clone();
            let n = node_id.to_owned();
            let s = child_sid.to_owned();
            let _ = tokio::task::spawn_blocking(move || eng.unregister_remote_child(&n, &s)).await;
            resp
        }
        RemoteSessionLifecycleOp::Cancel => {
            let eng = state.engine.clone();
            let n = node_id.to_owned();
            let s = child_sid.to_owned();
            let _ = tokio::task::spawn_blocking(move || {
                eng.mark_remote_child_consumed(&n, &s, 0, false)
            })
            .await;
            resp
        }
        RemoteSessionLifecycleOp::Send | RemoteSessionLifecycleOp::Wait => {
            let (parts, body) = resp.into_parts();
            let bytes = match axum::body::to_bytes(body, 2 * 1024 * 1024).await {
                Ok(b) => b,
                Err(_) => return Response::from_parts(parts, Body::empty()),
            };
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                let status = val.get("status").and_then(serde_json::Value::as_str);
                let has_apr = val
                    .get("has_pending_approval")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let eng = state.engine.clone();
                let n = node_id.to_owned();
                let s = child_sid.to_owned();
                if matches!(status, Some("done") | Some("error")) && !has_apr {
                    let seq = remote_completion_seq(&val);
                    let _ = tokio::task::spawn_blocking(move || {
                        eng.mark_remote_child_consumed(&n, &s, seq, false);
                    })
                    .await;
                } else if op == RemoteSessionLifecycleOp::Send {
                    let _ = tokio::task::spawn_blocking(move || {
                        eng.reactivate_remote_child(&n, &s);
                    })
                    .await;
                }
            }
            Response::from_parts(parts, Body::from(bytes))
        }
    }
}
