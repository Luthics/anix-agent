//! Delegation status, delivery-state probes, and parent detachment methods for [`WorkbenchEngine`].

use std::path::PathBuf;
use std::time::Instant;

use workbench_proto::{ApprovalPolicy, RemoteChildRef, ServerEvent, SnapshotOptions};

use super::WorkbenchEngine;

/// Lightweight snapshot of a target session's delivery, reply watermark, and delegation ownership.
#[derive(Debug, Clone, Default)]
pub struct SessionDeliveryProbe {
    pub is_busy: bool,
    pub supports_native_steer: bool,
    pub queued_count: usize,
    pub queued_message_ids: Vec<String>,
    pub has_pending_approval: bool,
    pub turns: u64,
    pub reply_seq: u64,
    pub completion_seq: u64,
    pub last_summary_id: Option<String>,
    pub leaf_id: Option<u64>,
    pub is_delegated: bool,
    pub parent_session_id: Option<String>,
    pub parent_node: Option<String>,
    pub workflow_run_id: Option<String>,
    pub workflow_step_key: Option<String>,
}

/// Outcome of registering a caller-supplied `--message-id` before submitting a prompt.
#[derive(Debug, Clone)]
pub enum IdempotentMessageBegin {
    /// No prior completed or in-flight execution: caller should submit the prompt now.
    Proceed(workbench_core::session::MessageDedupRecord),
    /// Turn already completed earlier: return cached output immediately without re-submitting.
    Replay(workbench_core::session::MessageDedupRecord),
    /// Turn is currently running in-flight: caller should wait/attach without re-submitting.
    AttachInflight(workbench_core::session::MessageDedupRecord),
    /// Same `message_id` was previously recorded for a different prompt text.
    Conflict(String),
}

impl WorkbenchEngine {
    /// Detach a delegated subagent session from its parent so it becomes a standalone root session
    /// and stops emitting `[Subagent Turn Completed]` / `[Subagent Approval Required]` wakeups.
    pub fn detach_session_parent(&self, session_id: &str) -> Result<bool, String> {
        let mut guard = self.lock_inner();
        let mut changed = false;
        let mut found = false;
        if let Some(sess) = guard.host.session_mut(session_id) {
            found = true;
            if sess.meta.parent_session_id.take().is_some() {
                changed = true;
            }
            if sess.meta.parent_node.take().is_some() {
                changed = true;
            }
            if sess.meta.parent_bot_id.take().is_some() {
                changed = true;
            }
            if sess.meta.delegated_by.take().is_some() {
                changed = true;
            }
            if changed && sess.persisted {
                self.persist_meta_sync(&sess.session_dir, &sess.meta);
            }
        } else if let Some((dir, mut meta)) = guard.host.store.find_session(session_id) {
            found = true;
            if meta.parent_session_id.take().is_some() {
                changed = true;
            }
            if meta.parent_node.take().is_some() {
                changed = true;
            }
            if meta.parent_bot_id.take().is_some() {
                changed = true;
            }
            if meta.delegated_by.take().is_some() {
                changed = true;
            }
            if changed {
                workbench_core::session::save_session_meta(&dir, &meta)
                    .map_err(|e| e.to_string())?;
            }
        }
        drop(guard);
        if !found {
            return Err(format!("session `{session_id}` not found"));
        }
        if changed {
            self.emit(ServerEvent::SessionsChanged);
        }
        Ok(changed)
    }

    /// Return the host node's configured default approval policy (`agent_config.default_mode`).
    pub fn default_approval_policy(&self) -> ApprovalPolicy {
        self.lock_inner().host.agent_config.default_mode
    }

    /// Look up the `(cwd, approval_policy)` of an existing session (open or on disk).
    pub fn session_cwd_and_policy(&self, session_id: &str) -> Option<(PathBuf, ApprovalPolicy)> {
        let guard = self.lock_inner();
        if let Some(sess) = guard.host.session(session_id) {
            return Some((sess.meta.cwd.clone(), sess.approvals.policy));
        }
        guard
            .host
            .store
            .find_session(session_id)
            .map(|(_, meta)| (meta.cwd, meta.approval_policy))
    }

    /// Return a structured delegation status snapshot for a managed Workbench session
    /// without stealing host focus or eagerly spawning an ACP worker
    /// (used by MCP `delegate` / `send` / `wait` / `cancel`, `anix-agent session wait`,
    /// and parent pull-watchers).
    pub fn session_delegation_status(&self, session_id: &str) -> Result<serde_json::Value, String> {
        let now = Instant::now();
        let snap = self.get_session_snapshot_no_focus(session_id, SnapshotOptions::default())?;
        let (
            completion_seq,
            reply_seq,
            active_leaf,
            workflow_run_id,
            workflow_step_key,
            parent_bot_id,
            goal_id,
            auto_resume,
            inflight,
        ) = {
            let guard = self.lock_inner();
            guard
                .host
                .session(&snap.session_id)
                .map(|s| {
                    (
                        s.meta.completion_seq,
                        s.meta.reply_seq,
                        s.meta.active_leaf,
                        s.meta.workflow_run_id.clone(),
                        s.meta.workflow_step_key.clone(),
                        s.meta.parent_bot_id.clone(),
                        s.meta.goal_id.clone(),
                        s.meta.auto_resume,
                        s.active_inflight.clone(),
                    )
                })
                .unwrap_or((0, 0, None, None, None, None, None, None, None))
        };
        let main_w = snap.workers.iter().find(|w| w.worker_id == "main");
        let is_busy = main_w.is_some_and(|w| w.busy);
        let queued_count = main_w.map(|w| w.queued_prompts.len()).unwrap_or(0);
        let turns = main_w.map(|w| w.total_turns).unwrap_or(0);
        let last_exit = main_w.and_then(|w| w.last_exit_code);
        let profile = match &snap.capabilities.kind {
            workbench_proto::BackendKind::Acp { profile } => profile.clone(),
            workbench_proto::BackendKind::NativeAnix => "anix".to_owned(),
        };
        let model = main_w
            .map(|w| w.model.clone())
            .filter(|m| !m.is_empty() && m != "default")
            .unwrap_or_else(|| snap.draft_model.clone());
        let status = if is_busy {
            "running"
        } else if last_exit.is_some_and(|c| c != 0) {
            "error"
        } else {
            "done"
        };

        // Extract latest assistant message text + stable item ID for concise parent consumption
        // and stale-reply deduplication (e.g. when a subsequent turn is interrupted before replying).
        let mut summary: Option<String> = None;
        let mut summary_id: Option<String> = None;
        for item in snap.timeline.items.iter().rev() {
            if let workbench_proto::TimelineItemKind::AssistantMessage { text, .. } = &item.kind
                && !text.trim().is_empty()
            {
                let trimmed = text.trim();
                let max_chars = 12_000;
                let out = if trimmed.chars().count() > max_chars {
                    let prefix: String = trimmed.chars().take(max_chars).collect();
                    format!(
                        "{prefix}\n… [truncated; read full session `{}`]",
                        snap.session_id
                    )
                } else {
                    trimmed.to_owned()
                };
                summary = Some(out);
                summary_id = Some(item.id.clone());
                break;
            }
        }

        let diffstat = if snap.workspace_mode.as_deref() == Some("worktree") && snap.cwd.is_dir() {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&snap.cwd)
                .args(["diff", "--stat", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let _ = now;
        Ok(serde_json::json!({
            "id": snap.session_id,
            "profile": profile,
            "workspace": snap.workspace_mode.clone().unwrap_or_else(|| "direct".to_owned()),
            "policy": snap.policy.as_str(),
            "acp_mode": snap.acp_mode,
            "status": status,
            "turns": turns,
            "resumable": true,
            "session_id": snap.session_id,
            "acp_session_id": snap.capabilities.external_session_id,
            "parent_session_id": snap.parent_session_id,
            "parent_node": snap.parent_node,
            "parent_bot_id": parent_bot_id,
            "goal_id": goal_id,
            "delegated_by": snap.delegated_by,
            "title": snap.title,
            "cwd": snap.cwd.display().to_string(),
            "branch": snap.worktree_branch,
            "model": model,
            "summary": summary,
            "final_text": summary,
            "summary_id": summary_id,
            "leaf_id": active_leaf,
            "workflow_run_id": workflow_run_id,
            "workflow_step_key": workflow_step_key,
            "auto_resume": auto_resume,
            "inflight": inflight,
            "last_exit_code": last_exit,
            "completion_seq": completion_seq,
            "reply_seq": reply_seq,
            "diffstat": diffstat,
            "has_pending_approval": !snap.pending_approvals.is_empty(),
            "pending_approvals": snap.pending_approvals,
            "has_pending_elicitation": !snap.pending_elicitations.is_empty(),
            "queued_count": queued_count,
            "supports_native_steer": snap.capabilities.supports_native_steer,
            "usage": main_w.map(|w| w.session_usage),
        }))
    }

    /// Lightweight in-memory probe of a session worker's delivery state, reply watermark, and
    /// delegation ownership without cloning timelines or spawning `git diff`.
    ///
    /// Defaults to `"main"` when `worker_id` is omitted, matching non-human `submit_prompt`
    /// delivery so background sends/waits never inspect a human-focused auxiliary worker by mistake.
    pub fn session_delivery_state(
        &self,
        session_id: &str,
        worker_id: Option<&str>,
    ) -> Option<SessionDeliveryProbe> {
        let guard = self.lock_inner();
        if let Some(sess) = guard.host.session(session_id) {
            let wid = worker_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("main");
            let st = sess.workers.get(wid);
            let is_busy = st.is_some_and(|w| {
                w.active_cycle_running
                    || w.awaiting_user_cycle
                    || w.compacting
                    || w.handle.busy
                    || w.has_pending_inbox_prompts()
            });
            let queued_message_ids: Vec<String> = st
                .map(|w| w.queued_prompts.iter().map(|q| q.id.clone()).collect())
                .unwrap_or_default();
            let queued_count = queued_message_ids.len();
            let has_pending_approval = !sess.approvals.is_empty();
            let turns = st.map(|w| w.total_turns).unwrap_or(0);
            let last_summary_id = sess.timeline.items().iter().rev().find_map(|item| {
                if let workbench_proto::TimelineItemKind::AssistantMessage { text, .. } = &item.kind
                    && !text.trim().is_empty()
                {
                    Some(item.id.clone())
                } else {
                    None
                }
            });
            return Some(SessionDeliveryProbe {
                is_busy,
                supports_native_steer: sess.capabilities.supports_native_steer,
                queued_count,
                queued_message_ids,
                has_pending_approval,
                turns,
                reply_seq: sess.meta.reply_seq,
                completion_seq: sess.meta.completion_seq,
                last_summary_id,
                leaf_id: sess.meta.active_leaf,
                is_delegated: sess.meta.parent_session_id.is_some()
                    || sess.meta.delegated_by.is_some(),
                parent_session_id: sess.meta.parent_session_id.clone(),
                parent_node: sess.meta.parent_node.clone(),
                workflow_run_id: sess.meta.workflow_run_id.clone(),
                workflow_step_key: sess.meta.workflow_step_key.clone(),
            });
        }
        guard
            .host
            .store
            .find_session(session_id)
            .map(|(_, meta)| SessionDeliveryProbe {
                is_busy: false,
                supports_native_steer: meta.acp_profile.as_deref().is_some_and(|p| {
                    matches!(
                        p.trim().to_ascii_lowercase().as_str(),
                        "agy" | "codex" | "claude"
                    )
                }),
                queued_count: 0,
                queued_message_ids: Vec::new(),
                has_pending_approval: false,
                turns: 0,
                reply_seq: meta.reply_seq,
                completion_seq: meta.completion_seq,
                last_summary_id: None,
                leaf_id: meta.active_leaf,
                is_delegated: meta.parent_session_id.is_some() || meta.delegated_by.is_some(),
                parent_session_id: meta.parent_session_id,
                parent_node: meta.parent_node,
                workflow_run_id: meta.workflow_run_id,
                workflow_step_key: meta.workflow_step_key,
            })
    }

    fn resolve_session_dir_for_dedup(&self, session_id: &str) -> Result<(String, PathBuf), String> {
        let canonical = self.ensure_session_loaded(session_id)?;
        let mut guard = self.lock_inner();
        let (persisted, dir, meta) = {
            let Some(sess) = guard.host.session(&canonical) else {
                return Err(format!("session `{session_id}` not found"));
            };
            (sess.persisted, sess.session_dir.clone(), sess.meta.clone())
        };
        if !persisted {
            if let Err(err) = guard.host.store.materialize_session(&dir, &meta) {
                return Err(format!("failed materializing session `{canonical}`: {err}"));
            }
            if let Some(sess) = guard.host.session_mut(&canonical) {
                sess.persisted = true;
            }
        }
        Ok((canonical, dir))
    }

    /// Check or register an idempotent `--message-id` turn for `session_id` (covering both native
    /// `anix` and ACP sessions across retries and daemon restarts).
    pub fn begin_idempotent_message(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        workflow_run_id: Option<&str>,
        workflow_step_key: Option<&str>,
    ) -> Result<IdempotentMessageBegin, String> {
        let clean_mid = message_id.trim();
        if clean_mid.is_empty() {
            return Err("message_id must not be empty".to_owned());
        }
        let (canonical, session_dir) = self.resolve_session_dir_for_dedup(session_id)?;
        let text_hash = workbench_core::session::prompt_text_sha256(text);
        let pre = self
            .session_delivery_state(&canonical, Some("main"))
            .unwrap_or_default();

        let mut records = workbench_core::session::load_session_message_dedup(&session_dir);
        if let Some(existing) = records.get(clean_mid).cloned() {
            if existing.text_sha256 != text_hash {
                return Ok(IdempotentMessageBegin::Conflict(format!(
                    "message_id `{clean_mid}` was already used on session `{canonical}` with different prompt text"
                )));
            }
            if existing.status != "running" {
                return Ok(IdempotentMessageBegin::Replay(existing));
            }
            if pre.is_busy {
                return Ok(IdempotentMessageBegin::AttachInflight(existing));
            }
            let progressed = pre.completion_seq > existing.pre_completion_seq
                || pre.reply_seq > existing.pre_reply_seq
                || (pre.leaf_id.is_some() && pre.leaf_id != existing.leaf_id_before);
            if progressed {
                if let Ok(snap) = self.session_delegation_status(&canonical)
                    && let Some(finalized) =
                        self.finish_idempotent_message(&canonical, clean_mid, &snap)
                {
                    return Ok(IdempotentMessageBegin::Replay(finalized));
                }
                return Ok(IdempotentMessageBegin::Replay(existing));
            }
            // Worker is idle and made zero progress since `"running"` was recorded (e.g. daemon
            // crashed before delivering the turn): refresh watermarks and safely retry once.
            let mut refreshed = existing;
            refreshed.updated_at = workbench_core::session::now_rfc3339();
            refreshed.pre_turns = pre.turns;
            refreshed.pre_completion_seq = pre.completion_seq;
            refreshed.pre_reply_seq = pre.reply_seq;
            refreshed.leaf_id_before = pre.leaf_id;
            records.insert(clean_mid.to_owned(), refreshed.clone());
            workbench_core::session::save_session_message_dedup(&session_dir, &records)
                .map_err(|e| format!("failed saving message dedup store: {e}"))?;
            return Ok(IdempotentMessageBegin::Proceed(refreshed));
        }

        let now = workbench_core::session::now_rfc3339();
        let rec = workbench_core::session::MessageDedupRecord {
            message_id: clean_mid.to_owned(),
            text_sha256: text_hash,
            status: "running".to_owned(),
            created_at: now.clone(),
            updated_at: now,
            pre_turns: pre.turns,
            pre_completion_seq: pre.completion_seq,
            pre_reply_seq: pre.reply_seq,
            leaf_id_before: pre.leaf_id,
            leaf_id_after: None,
            final_text: None,
            exit_code: None,
            usage: None,
            workflow_run_id: workflow_run_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            workflow_step_key: workflow_step_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        };
        records.insert(clean_mid.to_owned(), rec.clone());
        workbench_core::session::save_session_message_dedup(&session_dir, &records)
            .map_err(|e| format!("failed saving message dedup store: {e}"))?;
        Ok(IdempotentMessageBegin::Proceed(rec))
    }

    /// Finalize a previously started `--message-id` record once a turn reaches a terminal state.
    pub fn finish_idempotent_message(
        &self,
        session_id: &str,
        message_id: &str,
        snap: &serde_json::Value,
    ) -> Option<workbench_core::session::MessageDedupRecord> {
        let clean_mid = message_id.trim();
        if clean_mid.is_empty() {
            return None;
        }
        let status = snap
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("running");
        let has_pending_approval = snap
            .get("has_pending_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if status == "running" || has_pending_approval {
            return None;
        }
        let (_, session_dir) = self.resolve_session_dir_for_dedup(session_id).ok()?;
        let mut records = workbench_core::session::load_session_message_dedup(&session_dir);
        let rec = records.get_mut(clean_mid)?;
        rec.status = if status == "error" {
            "error".to_owned()
        } else {
            "done".to_owned()
        };
        rec.updated_at = workbench_core::session::now_rfc3339();
        rec.leaf_id_after = snap.get("leaf_id").and_then(serde_json::Value::as_u64);
        rec.final_text = snap
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        rec.exit_code = snap
            .get("last_exit_code")
            .and_then(serde_json::Value::as_i64)
            .map(|c| c as i32)
            .or_else(|| Some(if rec.status == "error" { 1 } else { 0 }));
        rec.usage = snap.get("usage").filter(|v| !v.is_null()).cloned();
        let out = rec.clone();
        let _ = workbench_core::session::save_session_message_dedup(&session_dir, &records);
        Some(out)
    }

    /// Roll back a `"running"` dedup entry if `submit_prompt` itself failed immediately.
    pub fn cancel_begin_idempotent_message(&self, session_id: &str, message_id: &str) {
        let clean_mid = message_id.trim();
        if clean_mid.is_empty() {
            return;
        }
        let Ok((_, session_dir)) = self.resolve_session_dir_for_dedup(session_id) else {
            return;
        };
        let mut records = workbench_core::session::load_session_message_dedup(&session_dir);
        if records
            .get(clean_mid)
            .is_some_and(|r| r.status == "running")
        {
            records.remove(clean_mid);
            let _ = workbench_core::session::save_session_message_dedup(&session_dir, &records);
        }
    }

    /// Persist a parent-side ownership record for a remote delegated subagent so the parent's
    /// pull-watcher can observe approvals and completions via `Admin -> Worker` `GET /status`
    /// without granting the worker any reverse write permission.
    pub fn register_remote_child(
        &self,
        parent_session_id: &str,
        node_id: &str,
        child_session_id: &str,
        initial_completion_seq: u64,
        active: bool,
    ) -> Result<(), String> {
        let node = node_id.trim();
        let child = child_session_id.trim();
        if node.is_empty() || child.is_empty() {
            return Err("node_id and child_session_id must not be empty".to_owned());
        }
        let mut guard = self.lock_inner();
        let update_vec = |children: &mut Vec<RemoteChildRef>| {
            if let Some(existing) = children
                .iter_mut()
                .find(|c| c.node_id.eq_ignore_ascii_case(node) && c.session_id == child)
            {
                existing.last_completion_seq =
                    existing.last_completion_seq.max(initial_completion_seq);
                existing.active = active;
            } else {
                children.push(RemoteChildRef {
                    node_id: node.to_owned(),
                    session_id: child.to_owned(),
                    last_completion_seq: initial_completion_seq,
                    last_approval_id: None,
                    active,
                });
            }
        };
        if let Some(sess) = guard.host.session_mut(parent_session_id) {
            update_vec(&mut sess.meta.remote_children);
            if sess.persisted {
                self.persist_meta_sync(&sess.session_dir, &sess.meta);
            }
            return Ok(());
        }
        if let Some((dir, mut meta)) = guard.host.store.find_session(parent_session_id) {
            update_vec(&mut meta.remote_children);
            workbench_core::session::save_session_meta(&dir, &meta).map_err(|e| e.to_string())?;
            return Ok(());
        }
        Err(format!("parent session `{parent_session_id}` not found"))
    }

    /// Re-arm active watching for a registered remote child (called after the parent sends a
    /// follow-up prompt or resolves an approval on that remote child).
    pub fn reactivate_remote_child(&self, node_id: &str, child_session_id: &str) {
        let node = node_id.trim();
        let child = child_session_id.trim();
        if node.is_empty() || child.is_empty() {
            return;
        }
        let mut guard = self.lock_inner();
        let mut updated_open = false;
        for (_, sess) in guard.host.sessions_iter_mut() {
            if let Some(rc) = sess
                .meta
                .remote_children
                .iter_mut()
                .find(|c| c.node_id.eq_ignore_ascii_case(node) && c.session_id == child)
            {
                rc.active = true;
                rc.last_approval_id = None;
                updated_open = true;
                if sess.persisted {
                    self.persist_meta_sync(&sess.session_dir, &sess.meta);
                }
            }
        }
        if !updated_open {
            for summary in guard.host.store.list_sessions() {
                let mut meta = summary.meta;
                if let Some(rc) = meta
                    .remote_children
                    .iter_mut()
                    .find(|c| c.node_id.eq_ignore_ascii_case(node) && c.session_id == child)
                {
                    rc.active = true;
                    rc.last_approval_id = None;
                    let _ = workbench_core::session::save_session_meta(&summary.session_dir, &meta);
                }
            }
        }
    }

    /// Advance persisted parent-side consumption progress for a remote child AFTER a completion
    /// or approval wakeup (or synchronous `/delegate`/`/send`/`/wait`) has been confirmed delivered.
    pub fn advance_remote_child_progress(
        &self,
        parent_session_id: &str,
        node_id: &str,
        child_session_id: &str,
        completion_seq: Option<u64>,
        approval_id: Option<Option<String>>,
        active: Option<bool>,
    ) {
        let node = node_id.trim();
        let child = child_session_id.trim();
        let mut guard = self.lock_inner();
        let apply = |children: &mut Vec<RemoteChildRef>| -> bool {
            let Some(rc) = children
                .iter_mut()
                .find(|c| c.node_id.eq_ignore_ascii_case(node) && c.session_id == child)
            else {
                return false;
            };
            if let Some(seq) = completion_seq {
                rc.last_completion_seq = rc.last_completion_seq.max(seq);
            }
            if let Some(apr) = approval_id.clone() {
                rc.last_approval_id = apr;
            }
            if let Some(act) = active {
                rc.active = act;
            }
            true
        };
        if let Some(sess) = guard.host.session_mut(parent_session_id) {
            if apply(&mut sess.meta.remote_children) && sess.persisted {
                self.persist_meta_sync(&sess.session_dir, &sess.meta);
            }
            return;
        }
        if let Some((dir, mut meta)) = guard.host.store.find_session(parent_session_id)
            && apply(&mut meta.remote_children)
        {
            let _ = workbench_core::session::save_session_meta(&dir, &meta);
        }
    }

    /// Advance consumption progress by `(node_id, child_session_id)` across whichever parent owns
    /// that remote child (used when synchronous `/send?wait_s` or `/wait` already returned the
    /// completed snapshot directly to the caller).
    pub fn mark_remote_child_consumed(
        &self,
        node_id: &str,
        child_session_id: &str,
        completion_seq: u64,
        active: bool,
    ) {
        let node = node_id.trim();
        let child = child_session_id.trim();
        if node.is_empty() || child.is_empty() {
            return;
        }
        let mut guard = self.lock_inner();
        let mut matched_open = false;
        for (_, sess) in guard.host.sessions_iter_mut() {
            if let Some(rc) = sess
                .meta
                .remote_children
                .iter_mut()
                .find(|c| c.node_id.eq_ignore_ascii_case(node) && c.session_id == child)
            {
                rc.last_completion_seq = rc.last_completion_seq.max(completion_seq);
                rc.active = active;
                matched_open = true;
                if sess.persisted {
                    self.persist_meta_sync(&sess.session_dir, &sess.meta);
                }
            }
        }
        if !matched_open {
            for summary in guard.host.store.list_sessions() {
                let mut meta = summary.meta;
                if let Some(rc) = meta
                    .remote_children
                    .iter_mut()
                    .find(|c| c.node_id.eq_ignore_ascii_case(node) && c.session_id == child)
                {
                    rc.last_completion_seq = rc.last_completion_seq.max(completion_seq);
                    rc.active = active;
                    let _ = workbench_core::session::save_session_meta(&summary.session_dir, &meta);
                }
            }
        }
    }

    /// Stop watching a remote child (e.g., when detached, cancelled, or deleted).
    pub fn unregister_remote_child(&self, node_id: &str, child_session_id: &str) {
        let node = node_id.trim();
        let child = child_session_id.trim();
        if node.is_empty() || child.is_empty() {
            return;
        }
        let mut guard = self.lock_inner();
        let mut removed_open = false;
        for (_, sess) in guard.host.sessions_iter_mut() {
            let before = sess.meta.remote_children.len();
            sess.meta
                .remote_children
                .retain(|c| !(c.node_id.eq_ignore_ascii_case(node) && c.session_id == child));
            if sess.meta.remote_children.len() != before {
                removed_open = true;
                if sess.persisted {
                    self.persist_meta_sync(&sess.session_dir, &sess.meta);
                }
            }
        }
        if !removed_open {
            for summary in guard.host.store.list_sessions() {
                let mut meta = summary.meta;
                let before = meta.remote_children.len();
                meta.remote_children
                    .retain(|c| !(c.node_id.eq_ignore_ascii_case(node) && c.session_id == child));
                if meta.remote_children.len() != before {
                    let _ = workbench_core::session::save_session_meta(&summary.session_dir, &meta);
                }
            }
        }
    }

    /// List all active `(parent_session_id, RemoteChildRef)` entries across open sessions and
    /// persisted `meta.json` parents (called on startup and by the pull-watcher).
    pub fn list_active_remote_children(&self, include_disk: bool) -> Vec<(String, RemoteChildRef)> {
        let guard = self.lock_inner();
        let mut seen_parents = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (pid, sess) in guard.host.sessions_iter() {
            seen_parents.insert(pid.clone());
            for rc in &sess.meta.remote_children {
                if rc.active {
                    out.push((pid.clone(), rc.clone()));
                }
            }
        }
        if include_disk {
            for summary in guard.host.store.list_sessions() {
                let meta = summary.meta;
                if seen_parents.contains(&meta.id) {
                    continue;
                }
                for rc in meta.remote_children {
                    if rc.active {
                        out.push((meta.id.clone(), rc));
                    }
                }
            }
        }
        out
    }
}
