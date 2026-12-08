//! Passive, Human-Controlled Notification Inbox for `cap://notify` reports.
//!
//! Incoming reports from lower-trust nodes (e.g. a Feishu-connected `tag:debug` agent)
//! land here with cryptographically stamped sender provenance (`from_node`, `from_role`,
//! `from_tags`) derived strictly from `APQT/1` `VerifiedCaller`. Notifications are NEVER
//! auto-injected into an agent prompt or executed without explicit human approval.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use hive_auth::{VerifiedCaller, sha256};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_NOTIFICATIONS: usize = 200;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Incoming JSON body accepted by `cap://notify.<node>` / `cap://notify` (plain text is also accepted).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotifyPayload {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub severity: String,
}

impl NotifyPayload {
    pub fn parse_body(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with('{')
            && let Ok(mut parsed) = serde_json::from_str::<Self>(trimmed)
        {
            if parsed.severity.trim().is_empty() {
                parsed.severity = "info".into();
            }
            if parsed.title.trim().is_empty() {
                parsed.title = parsed
                    .body
                    .lines()
                    .next()
                    .unwrap_or("Notification")
                    .chars()
                    .take(80)
                    .collect();
            }
            return parsed;
        }
        let title: String = trimmed
            .lines()
            .next()
            .unwrap_or("Notification")
            .chars()
            .take(80)
            .collect();
        Self {
            title,
            body: trimmed.to_owned(),
            severity: "info".into(),
        }
    }
}

/// Persisted notification record in the host's human-controlled inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRecord {
    pub id: String,
    pub created_at_ms: u64,
    /// Cryptographically verified sender node ID (never trusted from payload!).
    pub from_node: String,
    pub from_role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from_tags: Vec<String>,
    /// Trust classification: `"untrusted_report"` | `"peer_report"` | `"local"`.
    pub trust: String,
    /// Severity: `"info"` | `"warn"` | `"error"`.
    pub severity: String,
    pub title: String,
    pub body: String,
    pub read: bool,
}

impl NotificationRecord {
    pub fn from_caller(caller: &VerifiedCaller, payload: NotifyPayload) -> Self {
        let (from_node, from_role, from_tags, trust) = match caller {
            VerifiedCaller::LocalAdmin => (
                "local".to_owned(),
                "local_admin".to_owned(),
                Vec::new(),
                "local".to_owned(),
            ),
            VerifiedCaller::RemoteNode {
                node_id,
                role,
                tags,
                ..
            } => {
                let is_untrusted = *role != hive_auth::NodeRole::Admin
                    || tags.iter().any(|t| {
                        t.eq_ignore_ascii_case("debug") || t.eq_ignore_ascii_case("untrusted")
                    });
                (
                    node_id.clone(),
                    role.as_str().to_owned(),
                    tags.clone(),
                    if is_untrusted {
                        "untrusted_report".to_owned()
                    } else {
                        "peer_report".to_owned()
                    },
                )
            }
        };
        let severity = match payload.severity.trim().to_ascii_lowercase().as_str() {
            "warn" | "warning" => "warn",
            "error" | "err" | "critical" => "error",
            _ => "info",
        }
        .to_owned();
        Self {
            id: format!("ntf_{}", &Uuid::new_v4().simple().to_string()[..16]),
            created_at_ms: now_unix_ms(),
            from_node,
            from_role,
            from_tags,
            trust,
            severity,
            title: payload.title,
            body: payload.body,
            read: false,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DiskState {
    #[serde(default)]
    notifications: Vec<NotificationRecord>,
}

#[derive(Debug, Default)]
struct Inner {
    records: Vec<NotificationRecord>,
    digest: Option<[u8; 32]>,
}

/// Thread-safe, disk-persisted notification inbox (bounded ring buffer, atomic writes).
#[derive(Debug)]
pub struct NotificationStore {
    path: Option<PathBuf>,
    inner: RwLock<Inner>,
}

impl NotificationStore {
    pub fn open(path: Option<PathBuf>) -> Self {
        let mut records = Vec::new();
        let mut digest = None;
        if let Some(ref p) = path
            && p.is_file()
            && let Ok(raw) = fs::read(p)
        {
            digest = Some(sha256(&raw));
            if let Ok(disk) = serde_json::from_slice::<DiskState>(&raw) {
                records = disk.notifications;
            }
        }
        Self {
            path,
            inner: RwLock::new(Inner { records, digest }),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn reload_locked(&self, state: &mut Inner) {
        let Some(ref p) = self.path else {
            return;
        };
        let Ok(raw) = fs::read(p) else {
            return;
        };
        let d = sha256(&raw);
        if state.digest == Some(d) {
            return;
        }
        if let Ok(disk) = serde_json::from_slice::<DiskState>(&raw) {
            state.records = disk.notifications;
            state.digest = Some(d);
        }
    }

    fn persist_locked(&self, state: &mut Inner) {
        let Some(ref p) = self.path else {
            return;
        };
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let disk = DiskState {
            notifications: state.records.clone(),
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&disk) else {
            return;
        };
        let tmp = p.with_extension(format!("json.tmp.{}", std::process::id()));
        if fs::write(&tmp, &bytes).is_ok() {
            let _ = fs::remove_file(p);
            if fs::rename(&tmp, p).is_ok() {
                state.digest = Some(sha256(&bytes));
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    pub fn push(&self, record: NotificationRecord) -> NotificationRecord {
        if let Ok(mut guard) = self.inner.write() {
            self.reload_locked(&mut guard);
            guard.records.insert(0, record.clone());
            if guard.records.len() > MAX_NOTIFICATIONS {
                guard.records.truncate(MAX_NOTIFICATIONS);
            }
            self.persist_locked(&mut guard);
        }
        record
    }

    pub fn list(&self, unread_only: bool) -> Vec<NotificationRecord> {
        if let Ok(mut guard) = self.inner.write() {
            self.reload_locked(&mut guard);
            return guard
                .records
                .iter()
                .filter(|r| !unread_only || !r.read)
                .cloned()
                .collect();
        }
        Vec::new()
    }

    pub fn unread_count(&self) -> usize {
        self.list(true).len()
    }

    /// Mark one notification ID (or `"all"`) as read. Returns count updated.
    pub fn ack(&self, target: &str) -> usize {
        let Ok(mut guard) = self.inner.write() else {
            return 0;
        };
        self.reload_locked(&mut guard);
        let mut count = 0usize;
        for rec in &mut guard.records {
            if !rec.read && (target.eq_ignore_ascii_case("all") || rec.id == target) {
                rec.read = true;
                count += 1;
            }
        }
        if count > 0 {
            self.persist_locked(&mut guard);
        }
        count
    }

    /// Delete one notification ID (or `"all"`). Returns count removed.
    pub fn delete(&self, target: &str) -> usize {
        let Ok(mut guard) = self.inner.write() else {
            return 0;
        };
        self.reload_locked(&mut guard);
        let before = guard.records.len();
        if target.eq_ignore_ascii_case("all") {
            guard.records.clear();
        } else {
            guard.records.retain(|r| r.id != target);
        }
        let removed = before.saturating_sub(guard.records.len());
        if removed > 0 {
            self.persist_locked(&mut guard);
        }
        removed
    }
}
