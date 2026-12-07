//! Fan-out of raw `--trace-fd` JSONL lines so attached frontends can mirror a host-owned
//! worker's live event stream without spawning their own child process.

use std::sync::{Mutex, OnceLock, mpsc};

/// One raw trace line mirrored from a host-owned worker process.
#[derive(Debug, Clone)]
pub struct MirrorFrame {
    pub session_id: String,
    pub worker_id: String,
    pub instance_id: u64,
    pub line: String,
}

/// Multi-subscriber fan-out shared by every worker owned by one host process.
#[derive(Debug, Default)]
pub struct TraceMirror {
    subs: Mutex<Vec<mpsc::Sender<MirrorFrame>>>,
}

impl TraceMirror {
    /// Register a new subscriber. The receiver stops receiving once it is dropped.
    pub fn subscribe(&self) -> mpsc::Receiver<MirrorFrame> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut subs) = self.subs.lock() {
            subs.push(tx);
        }
        rx
    }

    /// Publish one mirrored trace line to every live subscriber.
    pub fn publish(&self, frame: MirrorFrame) {
        let Ok(mut subs) = self.subs.lock() else {
            return;
        };
        subs.retain(|tx| tx.send(frame.clone()).is_ok());
    }

    /// Current number of live subscribers (used for `/status` diagnostics).
    pub fn subscriber_count(&self) -> usize {
        self.subs.lock().map(|s| s.len()).unwrap_or(0)
    }
}

/// Process-wide mirror every locally spawned worker publishes into.
pub fn global() -> &'static TraceMirror {
    static GLOBAL: OnceLock<TraceMirror> = OnceLock::new();
    GLOBAL.get_or_init(TraceMirror::default)
}
