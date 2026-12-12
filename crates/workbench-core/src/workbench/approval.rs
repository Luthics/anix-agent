//! Headless, idempotent approval queue shared by TUI, WebUI, and Desktop clients.
//!
//! Each queued shell approval receives a stable `approval_id` so multiple attached UIs can display
//! the same prompt concurrently while guaranteeing atomic single-consumer resolution.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::approve::{ApprovalResponseWire, PendingApproval, extract_argv0, try_auto_decide};
pub use workbench_proto::{ApprovalDecision, ApprovalPolicy, ApprovalSummary};

static NEXT_APPROVAL_ID: AtomicU64 = AtomicU64::new(1);

/// Live queued approval holding its one-shot IPC responder.
#[derive(Debug)]
pub struct QueuedApproval {
    pub approval_id: String,
    pub session_id: String,
    pub pending: PendingApproval,
    /// `true` when mirrored from a remote `anix-agent` host daemon rather than a local socket.
    pub remote: bool,
}

impl QueuedApproval {
    pub fn summary(&self) -> ApprovalSummary {
        ApprovalSummary {
            approval_id: self.approval_id.clone(),
            session_id: self.session_id.clone(),
            worker_id: self.pending.worker_id.clone(),
            cmd: self.pending.cmd.clone(),
            cwd: self.pending.cwd.clone(),
            always_allow_bin: extract_argv0(&self.pending.cmd),
            remote: self.remote,
        }
    }
}

/// Result of submitting a newly received [`PendingApproval`] into [`ApprovalQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueApprovalOutcome {
    /// Automatically decided by current policy (`auto`, `plan`, safe command, or `always_allowed`).
    AutoDecided {
        worker_id: String,
        cmd: String,
        response: ApprovalResponseWire,
    },
    /// Added to the interactive queue; `became_front` is `true` if the queue transitioned 0 -> 1.
    Queued {
        summary: ApprovalSummary,
        became_front: bool,
    },
}

/// Outcome of resolving a queued approval by `approval_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedApproval {
    pub approval_id: String,
    pub worker_id: String,
    pub original_cmd: String,
    pub final_cmd: Option<String>,
    pub decision: ApprovalDecision,
    /// Executable name (`argv[0]`) added to session `always_allowed` (and optionally persisted).
    pub added_always_allow_bin: Option<String>,
    /// True if caller should persist `added_always_allow_bin` into global `config.json`.
    pub persist_always_allow: bool,
    /// Optional human-readable deny/abort reason sent back to the worker.
    pub deny_reason: Option<String>,
    /// Number of additional queued approvals auto-resolved after `always_allowed` expanded.
    pub auto_resolved_following: usize,
}

/// Session-scoped approval queue, policy, and `always_allowed` set.
#[derive(Debug)]
pub struct ApprovalQueue {
    pub policy: ApprovalPolicy,
    pub always_allowed: HashSet<String>,
    queue: VecDeque<QueuedApproval>,
}

impl ApprovalQueue {
    pub fn new(policy: ApprovalPolicy, always_allowed: HashSet<String>) -> Self {
        Self {
            policy,
            always_allowed,
            queue: VecDeque::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Number of approvals waiting *behind* the currently active front item.
    pub fn waiting_behind_front(&self) -> usize {
        self.queue.len().saturating_sub(1)
    }

    pub fn front(&self) -> Option<&QueuedApproval> {
        self.queue.front()
    }

    pub fn summaries(&self) -> Vec<ApprovalSummary> {
        self.queue.iter().map(QueuedApproval::summary).collect()
    }

    /// Evaluate policy/always-allow immediately; queue only when interactive confirmation is needed.
    pub fn enqueue(
        &mut self,
        session_id: impl Into<String>,
        pending: PendingApproval,
    ) -> EnqueueApprovalOutcome {
        if let Some(decision) = try_auto_decide(self.policy, &self.always_allowed, &pending.cmd) {
            let worker_id = pending.worker_id.clone();
            let cmd = pending.cmd.clone();
            apply_wire_decision(pending, decision.clone());
            return EnqueueApprovalOutcome::AutoDecided {
                worker_id,
                cmd,
                response: decision,
            };
        }
        let became_front = self.queue.is_empty();
        let approval_id = format!("apr-{}", NEXT_APPROVAL_ID.fetch_add(1, Ordering::Relaxed));
        let entry = QueuedApproval {
            approval_id,
            session_id: session_id.into(),
            pending,
            remote: false,
        };
        let summary = entry.summary();
        self.queue.push_back(entry);
        EnqueueApprovalOutcome::Queued {
            summary,
            became_front,
        }
    }

    /// Mirror a host-owned pending approval into the local UI queue without auto-deciding it.
    ///
    /// Returns `true` if the entry was newly inserted and became the front item.
    pub fn enqueue_remote(&mut self, summary: ApprovalSummary) -> bool {
        if self
            .queue
            .iter()
            .any(|entry| entry.approval_id == summary.approval_id)
        {
            return false;
        }
        let became_front = self.queue.is_empty();
        self.queue.push_back(QueuedApproval {
            approval_id: summary.approval_id,
            session_id: summary.session_id,
            pending: PendingApproval::detached(summary.worker_id, summary.cmd, summary.cwd),
            remote: true,
        });
        became_front
    }

    /// Remove a mirrored remote approval (e.g. after resolution by this or another client).
    pub fn dismiss_remote(&mut self, approval_id: &str) -> bool {
        if let Some(idx) = self
            .queue
            .iter()
            .position(|entry| entry.remote && entry.approval_id == approval_id)
        {
            self.queue.remove(idx);
            true
        } else {
            false
        }
    }

    /// Drop all mirrored remote approvals (e.g. when switching sessions or disconnecting from host).
    pub fn clear_remote(&mut self) {
        self.queue.retain(|entry| !entry.remote);
    }

    /// Abort and remove all pending approvals belonging to `worker_id` (e.g. on Stop/Interrupt or
    /// worker exit) so stale cards never linger in UI clients or block idle sleep.
    pub fn cancel_for_worker(&mut self, worker_id: &str, reason: &str) -> Vec<String> {
        let mut cancelled = Vec::new();
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(entry) = self.queue.pop_front() {
            if entry.pending.worker_id == worker_id {
                cancelled.push(entry.approval_id);
                if !entry.remote {
                    apply_wire_decision(
                        entry.pending,
                        ApprovalResponseWire::Abort {
                            reason: reason.to_owned(),
                        },
                    );
                }
            } else {
                kept.push_back(entry);
            }
        }
        self.queue = kept;
        cancelled
    }

    /// Re-evaluate queued items against the current policy and `always_allowed` set, auto-resolving
    /// any front items that no longer need interactive approval. Returns count auto-resolved.
    pub fn drain_auto_decidable_front(&mut self) -> usize {
        self.drain_auto_decidable_front_ids().len()
    }

    /// Like [`Self::drain_auto_decidable_front`], returning the `approval_id`s that were auto-resolved.
    pub fn drain_auto_decidable_front_ids(&mut self) -> Vec<String> {
        let mut resolved = Vec::new();
        while let Some(front) = self.queue.front() {
            if let Some(decision) =
                try_auto_decide(self.policy, &self.always_allowed, &front.pending.cmd)
            {
                if let Some(entry) = self.queue.pop_front() {
                    let id = entry.approval_id;
                    apply_wire_decision(entry.pending, decision);
                    resolved.push(id);
                }
            } else {
                break;
            }
        }
        resolved
    }

    /// Atomically resolve a specific pending approval by `approval_id`.
    ///
    /// Returns `None` if `approval_id` was already resolved by another client or expired.
    pub fn resolve(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Option<ResolvedApproval> {
        let idx = self
            .queue
            .iter()
            .position(|entry| entry.approval_id == approval_id)?;
        let entry = self.queue.remove(idx)?;
        let worker_id = entry.pending.worker_id.clone();
        let original_cmd = entry.pending.cmd.clone();
        let mut final_cmd = None;
        let mut added_always_allow_bin = None;
        let mut persist_always_allow = false;
        let mut deny_reason = None;

        match &decision {
            ApprovalDecision::AllowOnce => {
                final_cmd = Some(original_cmd.clone());
                entry.pending.allow(original_cmd.clone());
            }
            ApprovalDecision::AllowAlwaysSession => {
                if let Some(bin) = extract_argv0(&original_cmd) {
                    self.always_allowed.insert(bin.clone());
                    added_always_allow_bin = Some(bin);
                }
                final_cmd = Some(original_cmd.clone());
                entry.pending.allow(original_cmd.clone());
            }
            ApprovalDecision::AllowAlwaysPersistent => {
                if let Some(bin) = extract_argv0(&original_cmd) {
                    self.always_allowed.insert(bin.clone());
                    added_always_allow_bin = Some(bin);
                    persist_always_allow = true;
                }
                final_cmd = Some(original_cmd.clone());
                entry.pending.allow(original_cmd.clone());
            }
            ApprovalDecision::Deny { reason } => {
                let text = match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(r) => format!("Denied by user: {r}"),
                    None => "Denied by user".to_owned(),
                };
                deny_reason = Some(text.clone());
                entry.pending.deny(text);
            }
            ApprovalDecision::Edit { cmd } => {
                let trimmed = cmd.trim().to_owned();
                if trimmed.is_empty() {
                    let text = "Edited command was empty".to_owned();
                    deny_reason = Some(text.clone());
                    entry.pending.deny(text);
                } else {
                    final_cmd = Some(trimmed.clone());
                    entry.pending.allow(trimmed);
                }
            }
            ApprovalDecision::Abort { reason } => {
                let text = reason
                    .clone()
                    .unwrap_or_else(|| "Aborted by user".to_owned());
                deny_reason = Some(text.clone());
                entry.pending.abort(text);
            }
        }

        let auto_resolved_following = self.drain_auto_decidable_front();
        Some(ResolvedApproval {
            approval_id: entry.approval_id,
            worker_id,
            original_cmd,
            final_cmd,
            decision,
            added_always_allow_bin,
            persist_always_allow,
            deny_reason,
            auto_resolved_following,
        })
    }

    /// Resolve the front pending approval (convenience helper for single-focus UIs like TUI).
    pub fn resolve_front(&mut self, decision: ApprovalDecision) -> Option<ResolvedApproval> {
        let id = self.queue.front()?.approval_id.clone();
        self.resolve(&id, decision)
    }

    /// Deny all remaining pending approvals (e.g. during session switch).
    pub fn deny_all(&mut self, reason: &str) {
        while let Some(entry) = self.queue.pop_front() {
            entry.pending.deny(reason);
        }
    }

    /// Abort all remaining pending approvals (e.g. during workbench shutdown).
    pub fn abort_all(&mut self, reason: &str) {
        while let Some(entry) = self.queue.pop_front() {
            entry.pending.abort(reason);
        }
    }
}

fn apply_wire_decision(pending: PendingApproval, decision: ApprovalResponseWire) {
    match decision {
        ApprovalResponseWire::Allow { cmd } => pending.allow(cmd),
        ApprovalResponseWire::Deny { reason } => pending.deny(reason),
        ApprovalResponseWire::Abort { reason } => pending.abort(reason),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn fake_pending(cmd: &str) -> (PendingApproval, mpsc::Receiver<ApprovalResponseWire>) {
        PendingApproval::new_for_test("main", cmd, "/tmp")
    }

    #[test]
    fn idempotent_resolution_and_always_allow_cascade() {
        let mut q = ApprovalQueue::new(ApprovalPolicy::Ask, HashSet::new());

        // Safe read-only commands auto-allow immediately without entering the queue.
        let (safe_p, safe_rx) = fake_pending("ls -la");
        let safe_out = q.enqueue("s-1", safe_p);
        assert!(matches!(
            safe_out,
            EnqueueApprovalOutcome::AutoDecided {
                response: ApprovalResponseWire::Allow { .. },
                ..
            }
        ));
        assert!(matches!(
            safe_rx.try_recv().unwrap(),
            ApprovalResponseWire::Allow { .. }
        ));
        assert!(q.is_empty());

        // Queue two `cargo` mutations; approving the first with AllowAlwaysSession must
        // auto-drain the second and remain idempotent if resolved again by another client.
        let (p1, rx1) = fake_pending("cargo build");
        let (p2, rx2) = fake_pending("cargo test");
        let id1 = match q.enqueue("s-1", p1) {
            EnqueueApprovalOutcome::Queued {
                summary,
                became_front,
            } => {
                assert!(became_front);
                summary.approval_id
            }
            other => panic!("expected Queued, got {other:?}"),
        };
        assert!(matches!(
            q.enqueue("s-1", p2),
            EnqueueApprovalOutcome::Queued {
                became_front: false,
                ..
            }
        ));
        assert_eq!(q.len(), 2);
        assert_eq!(q.waiting_behind_front(), 1);

        let res = q
            .resolve(&id1, ApprovalDecision::AllowAlwaysSession)
            .expect("first resolve must succeed");
        assert_eq!(res.added_always_allow_bin.as_deref(), Some("cargo"));
        assert_eq!(res.auto_resolved_following, 1);
        assert!(q.is_empty());
        assert!(matches!(
            rx1.try_recv().unwrap(),
            ApprovalResponseWire::Allow { .. }
        ));
        assert!(matches!(
            rx2.try_recv().unwrap(),
            ApprovalResponseWire::Allow { .. }
        ));

        // Second client trying to resolve the same approval_id is safely ignored.
        assert!(q.resolve(&id1, ApprovalDecision::AllowOnce).is_none());
    }

    #[test]
    fn plan_mode_auto_denies_mutations() {
        let mut q = ApprovalQueue::new(ApprovalPolicy::Plan, HashSet::new());
        let (p, rx) = fake_pending("rm -rf target");
        let out = q.enqueue("s-1", p);
        assert!(matches!(
            out,
            EnqueueApprovalOutcome::AutoDecided {
                response: ApprovalResponseWire::Deny { .. },
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ApprovalResponseWire::Deny { .. }
        ));
    }

    #[test]
    fn remote_approval_enqueue_dedup_dismiss_and_clear() {
        let mut q = ApprovalQueue::new(ApprovalPolicy::Ask, HashSet::new());
        let s1 = ApprovalSummary {
            approval_id: "apr-100".into(),
            session_id: "s-remote".into(),
            worker_id: "main".into(),
            cmd: "rm -rf /tmp/demo".into(),
            cwd: "/tmp".into(),
            always_allow_bin: Some("rm".into()),
            remote: true,
        };
        let s2 = ApprovalSummary {
            approval_id: "apr-101".into(),
            session_id: "s-remote".into(),
            worker_id: "w1".into(),
            cmd: "git push".into(),
            cwd: "/tmp".into(),
            always_allow_bin: Some("git".into()),
            remote: true,
        };

        assert!(q.enqueue_remote(s1.clone()));
        assert!(!q.enqueue_remote(s1)); // duplicate ignored
        assert!(!q.enqueue_remote(s2)); // queued behind front
        assert_eq!(q.len(), 2);
        assert!(q.front().unwrap().remote);
        assert_eq!(q.front().unwrap().approval_id, "apr-100");

        assert!(q.dismiss_remote("apr-100"));
        assert!(!q.dismiss_remote("apr-100"));
        assert_eq!(q.front().unwrap().approval_id, "apr-101");

        q.clear_remote();
        assert!(q.is_empty());
    }
}
