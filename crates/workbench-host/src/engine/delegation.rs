//! Delegation status, delivery-state probes, and parent detachment methods for [`WorkbenchEngine`].

use std::path::PathBuf;
use std::time::Instant;

use workbench_proto::{ApprovalPolicy, ServerEvent};

use super::WorkbenchEngine;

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
    /// (used by MCP `delegate` / `send` / `wait` / `cancel` and `anix-agent session wait`).
    pub fn session_delegation_status(&self, session_id: &str) -> Result<serde_json::Value, String> {
        let now = Instant::now();
        let snap = self.open_or_get_session(session_id)?;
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
            "status": status,
            "turns": turns,
            "resumable": true,
            "session_id": snap.session_id,
            "acp_session_id": snap.capabilities.external_session_id,
            "parent_session_id": snap.parent_session_id,
            "parent_node": snap.parent_node,
            "delegated_by": snap.delegated_by,
            "title": snap.title,
            "cwd": snap.cwd.display().to_string(),
            "branch": snap.worktree_branch,
            "model": model,
            "summary": summary,
            "summary_id": summary_id,
            "last_exit_code": last_exit,
            "diffstat": diffstat,
            "has_pending_approval": !snap.pending_approvals.is_empty(),
            "pending_approvals": snap.pending_approvals,
            "has_pending_elicitation": !snap.pending_elicitations.is_empty(),
            "queued_count": queued_count,
            "supports_native_steer": snap.capabilities.supports_native_steer,
            "usage": main_w.map(|w| w.session_usage),
        }))
    }

    /// Lightweight in-memory probe of a session worker's `(is_busy, supports_native_steer, queued_count, turns)`
    /// without cloning timelines or spawning `git diff`.
    pub fn session_delivery_state(
        &self,
        session_id: &str,
        worker_id: Option<&str>,
    ) -> Option<(bool, bool, usize, u64)> {
        let guard = self.lock_inner();
        let sess = guard.host.session(session_id)?;
        let wid = worker_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&sess.focused_worker);
        let st = sess.workers.get(wid);
        let is_busy = st.is_some_and(|w| {
            w.active_cycle_running || w.awaiting_user_cycle || w.compacting || w.handle.busy
        });
        let queued_count = st.map(|w| w.queued_prompts.len()).unwrap_or(0);
        let turns = st.map(|w| w.total_turns).unwrap_or(0);
        Some((
            is_busy,
            sess.capabilities.supports_native_steer,
            queued_count,
            turns,
        ))
    }
}
