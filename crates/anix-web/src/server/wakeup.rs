//! Reactive parent-ownership wakeup loop for delegated subagents ("whoever spawns a subagent
//! owns it"): formats approval/completion wakeups and delivers them back to the local or remote
//! parent session unless a synchronous waiter is already listening.

use super::*;

pub(super) fn format_parent_approval_wakeup(
    child_ref: &str,
    title: &str,
    approval: &workbench_proto::ApprovalSummary,
) -> String {
    format!(
        "[Subagent Approval Required]\n\
         - child_id: {child_ref}\n\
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
    let mut msg = format!(
        "[Subagent Turn Completed]\n\
         - child_id: {child_ref}\n\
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

pub(super) async fn deliver_parent_wakeup(
    state: AppState,
    parent_node: Option<String>,
    parent_session_id: String,
    child_ref: String,
    text: String,
) {
    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let remote_target = parent_node.as_deref().map(str::trim).filter(|n| {
        !n.is_empty() && !n.eq_ignore_ascii_case("local") && local_node_id.as_deref() != Some(*n)
    });

    if let Some(remote_node) = remote_target {
        let Some(ref hive) = state.hive else {
            return;
        };
        let payload = serde_json::json!({
            "text": text,
            "from_session": child_ref,
            "hop": 1,
            "delivery": "queue",
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let api_path = format!("api/sessions/{parent_session_id}/send");
            let _ = call_internal_json_on_remote_node(hive, remote_node, "POST", &api_path, &bytes)
                .await;
        }
        return;
    }

    let eng = state.engine.clone();
    let _ = tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::SendPrompt {
            session_id: parent_session_id,
            worker_id: Some("main".to_owned()),
            text,
            media_ids: Vec::new(),
            local_media: Vec::new(),
            delivery: workbench_proto::PromptDelivery::Queue,
        })
    })
    .await;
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

/// Daemon background watcher implementing reactive parent ownership ("whoever spawns a subagent
/// owns it"): automatically wakes up the parent session (local or remote Hive node) whenever a
/// delegated child requests approval or finishes a turn, unless the parent is already synchronously
/// blocking inside `/wait` / `/delegate` / `/send?wait_s`.
pub async fn run_delegated_parent_wakeup_loop(state: AppState, stop: Arc<AtomicBool>) {
    let mut rx = state.engine.subscribe_events();
    let mut was_busy: HashMap<String, bool> = state
        .engine
        .list_sessions()
        .into_iter()
        .map(|s| (s.id, s.is_busy))
        .collect();
    let mut notified_approvals: HashSet<String> = HashSet::new();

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
                notified_approvals.remove(&approval_id);
            }
            ServerEvent::ApprovalRequested {
                session_id,
                approval,
                ..
            } => {
                if notified_approvals.len() > 2048 {
                    notified_approvals.clear();
                }
                if !notified_approvals.insert(approval.approval_id.clone()) {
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
                let parent_node = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let title = snap
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&session_id);
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let child_ref = match (&parent_node, local_node) {
                    (Some(_), Some(ln)) => format!("{ln}:{session_id}"),
                    _ => session_id.clone(),
                };
                let msg = format_parent_approval_wakeup(&child_ref, title, &approval);
                let st_send = state.clone();
                tokio::spawn(async move {
                    deliver_parent_wakeup(st_send, parent_node, parent_sid, child_ref, msg).await;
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
                let Some(dedup_key) = ({
                    let Ok(mut guard) = state.delivered_wakeup_keys.lock() else {
                        continue;
                    };
                    let next = completion_wakeup_dedup_key(&snap, guard.get(&session_id));
                    if let Some(ref k) = next {
                        if guard.len() > 2048 {
                            guard.clear();
                        }
                        guard.insert(session_id.clone(), k.clone());
                    }
                    next
                }) else {
                    continue;
                };
                let _ = dedup_key;
                let parent_node = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let child_ref = match (&parent_node, local_node) {
                    (Some(_), Some(ln)) => format!("{ln}:{session_id}"),
                    _ => session_id.clone(),
                };
                let msg = format_parent_completion_wakeup(&child_ref, &snap);
                let st_send = state.clone();
                tokio::spawn(async move {
                    deliver_parent_wakeup(st_send, parent_node, parent_sid, child_ref, msg).await;
                });
            }
            _ => {}
        }
    }
}
