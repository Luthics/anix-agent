//! Headless, idempotent ACP `elicitation/create` queue shared by TUI, WebUI, and Desktop clients.
//!
//! Each queued interactive elicitation receives a stable `elicitation_id` so multiple attached UIs
//! can render the same form/URL card concurrently while guaranteeing atomic single-consumer
//! resolution back to the blocked ACP bridge.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::approve::PendingElicitation;
pub use workbench_proto::{ElicitationDecision, ElicitationMode, ElicitationSummary};

static NEXT_ELICITATION_ID: AtomicU64 = AtomicU64::new(1);

/// Live queued ACP elicitation holding its one-shot UDS responder.
#[derive(Debug)]
pub struct QueuedElicitation {
    pub elicitation_id: String,
    pub session_id: String,
    pub pending: PendingElicitation,
    /// `true` when mirrored from a remote `anix-agent` host daemon rather than a local socket.
    pub remote: bool,
}

impl QueuedElicitation {
    pub fn summary(&self) -> ElicitationSummary {
        ElicitationSummary {
            elicitation_id: self.elicitation_id.clone(),
            session_id: self.session_id.clone(),
            worker_id: self.pending.worker_id.clone(),
            tool_call_id: self.pending.tool_call_id.clone(),
            mode: self.pending.mode,
            message: self.pending.message.clone(),
            url: self.pending.url.clone(),
            requested_schema: self.pending.requested_schema.clone(),
        }
    }
}

/// Session-scoped queue of pending ACP `elicitation/create` requests.
#[derive(Debug, Default)]
pub struct ElicitationQueue {
    queue: VecDeque<QueuedElicitation>,
}

impl ElicitationQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn front(&self) -> Option<&QueuedElicitation> {
        self.queue.front()
    }

    pub fn summaries(&self) -> Vec<ElicitationSummary> {
        self.queue.iter().map(QueuedElicitation::summary).collect()
    }

    /// Enqueue a locally received UDS elicitation request.
    /// Returns `(summary, became_front)`.
    pub fn enqueue(
        &mut self,
        session_id: impl Into<String>,
        pending: PendingElicitation,
    ) -> (ElicitationSummary, bool) {
        let became_front = self.queue.is_empty();
        let elicitation_id = format!(
            "elc-{}",
            NEXT_ELICITATION_ID.fetch_add(1, Ordering::Relaxed)
        );
        let entry = QueuedElicitation {
            elicitation_id,
            session_id: session_id.into(),
            pending,
            remote: false,
        };
        let summary = entry.summary();
        self.queue.push_back(entry);
        (summary, became_front)
    }

    /// Resolve a queued elicitation by `elicitation_id` (idempotent: returns `false` if already
    /// resolved by another UI client).
    pub fn resolve_by_id(&mut self, elicitation_id: &str, decision: ElicitationDecision) -> bool {
        let Some(pos) = self
            .queue
            .iter()
            .position(|e| e.elicitation_id == elicitation_id)
        else {
            return false;
        };
        let Some(entry) = self.queue.remove(pos) else {
            return false;
        };
        entry.pending.resolve(decision);
        true
    }

    /// Mirror a pending elicitation received from a remote host daemon (deduplicating by ID).
    /// Returns `true` if this entry became the front card.
    pub fn enqueue_remote(&mut self, summary: ElicitationSummary) -> bool {
        if self
            .queue
            .iter()
            .any(|e| e.elicitation_id == summary.elicitation_id)
        {
            return false;
        }
        let became_front = self.queue.is_empty();
        let pending = PendingElicitation::detached(
            summary.worker_id,
            summary.tool_call_id,
            summary.mode,
            summary.message,
            summary.url,
            summary.requested_schema,
        );
        self.queue.push_back(QueuedElicitation {
            elicitation_id: summary.elicitation_id,
            session_id: summary.session_id,
            pending,
            remote: true,
        });
        became_front
    }

    /// Dismiss a remote-mirrored elicitation after another client resolved it on the host.
    pub fn dismiss_remote(&mut self, elicitation_id: &str) -> bool {
        let Some(pos) = self
            .queue
            .iter()
            .position(|e| e.remote && e.elicitation_id == elicitation_id)
        else {
            return false;
        };
        self.queue.remove(pos);
        true
    }

    /// Drop all remote-mirrored elicitations (e.g. on socket disconnect or fresh snapshot).
    pub fn clear_remote(&mut self) {
        self.queue.retain(|e| !e.remote);
    }

    /// Cancel and remove all pending elicitations belonging to `worker_id` (e.g. on Stop/Interrupt
    /// or worker exit) so stale cards never linger in UI clients or block idle sleep.
    pub fn cancel_for_worker(&mut self, worker_id: &str) -> Vec<String> {
        let mut cancelled = Vec::new();
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(entry) = self.queue.pop_front() {
            if entry.pending.worker_id == worker_id {
                cancelled.push(entry.elicitation_id);
                if !entry.remote {
                    entry.pending.resolve(ElicitationDecision::Cancel);
                }
            } else {
                kept.push_back(entry);
            }
        }
        self.queue = kept;
        cancelled
    }

    /// Cancel and drain every queued elicitation cleanly (used on worker/session shutdown).
    pub fn cancel_all(&mut self) {
        while let Some(entry) = self.queue.pop_front() {
            entry.pending.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn elicitation_queue_enqueues_resolves_idempotently_and_mirrors_remote() {
        let mut q = ElicitationQueue::new();
        let (pending, rx) = PendingElicitation::new_for_test(
            "main",
            "Choose a language",
            Some(json!({ "type": "object", "properties": { "q1": { "type": "string" } } })),
        );
        let (summary, became_front) = q.enqueue("s-1", pending);
        assert!(became_front);
        assert_eq!(q.len(), 1);

        let mut content = serde_json::Map::new();
        content.insert("q1".into(), json!("rust"));
        assert!(q.resolve_by_id(
            &summary.elicitation_id,
            ElicitationDecision::Accept {
                content: content.clone()
            }
        ));
        assert!(!q.resolve_by_id(&summary.elicitation_id, ElicitationDecision::Cancel));
        assert!(q.is_empty());
        assert_eq!(rx.recv().unwrap(), ElicitationDecision::Accept { content });

        // Remote mirror dedup + dismiss
        assert!(q.enqueue_remote(summary.clone()));
        assert!(!q.enqueue_remote(summary.clone()));
        assert_eq!(q.len(), 1);
        assert!(q.dismiss_remote(&summary.elicitation_id));
        assert!(q.is_empty());
    }
}
