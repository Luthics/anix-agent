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
use tokio::sync::watch;
use uuid::Uuid;

const MAX_NOTIFICATIONS: usize = 200;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_outbox_level() -> String {
    "ambient".to_owned()
}

/// Normalize an attention-graded Outbox priority level (`digest` | `ambient` | `interrupt`).
pub fn normalize_outbox_level(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "digest" | "low" | "silent" => "digest",
        "interrupt" | "urgent" | "high" | "critical" => "interrupt",
        _ => "ambient",
    }
}

/// Incoming JSON body accepted by `cap://notify.<node>` / `cap://notify` / Bot Outbox (plain text is also accepted).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotifyPayload {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub severity: String,
    /// Attention-graded delivery level: `"digest"` | `"ambient"` | `"interrupt"`.
    #[serde(default = "default_outbox_level")]
    pub level: String,
    /// Optional originating Always-On Bot ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    /// Optional originating asynchronous [`BotRequest`] ID for interactive human resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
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
            parsed.level = normalize_outbox_level(&parsed.level).to_owned();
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
            level: default_outbox_level(),
            bot_id: None,
            request_id: None,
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
    /// Attention-graded outbox level: `"digest"` | `"ambient"` | `"interrupt"`.
    #[serde(default = "default_outbox_level")]
    pub level: String,
    /// Optional originating Always-On Bot ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    /// Optional originating asynchronous [`BotRequest`] ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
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
        let level = normalize_outbox_level(&payload.level).to_owned();
        let bot_id = payload
            .bot_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let request_id = payload
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Self {
            id: format!("ntf_{}", &Uuid::new_v4().simple().to_string()[..16]),
            created_at_ms: now_unix_ms(),
            from_node,
            from_role,
            from_tags,
            trust,
            severity,
            level,
            bot_id,
            request_id,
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
    rev_tx: watch::Sender<u64>,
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
        let (rev_tx, _rev_rx) = watch::channel(0u64);
        Self {
            path,
            inner: RwLock::new(Inner { records, digest }),
            rev_tx,
        }
    }

    /// Subscribe to live mutation revisions (`push` / `ack` / `delete`) of this inbox.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.rev_tx.subscribe()
    }

    fn bump_rev(&self) {
        self.rev_tx.send_modify(|v| *v = v.wrapping_add(1));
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
        let disk = DiskState {
            notifications: state.records.clone(),
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&disk) else {
            return;
        };
        if workbench_proto::write_file_atomic_0600(p, &bytes).is_ok() {
            state.digest = Some(sha256(&bytes));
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
        self.bump_rev();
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
            drop(guard);
            self.bump_rev();
        }
        count
    }

    /// Mark any unread notification associated with `request_id` as read.
    pub fn ack_by_request_id(&self, request_id: &str) -> usize {
        let Ok(mut guard) = self.inner.write() else {
            return 0;
        };
        self.reload_locked(&mut guard);
        let mut count = 0usize;
        for rec in &mut guard.records {
            if !rec.read && rec.request_id.as_deref() == Some(request_id) {
                rec.read = true;
                count += 1;
            }
        }
        if count > 0 {
            self.persist_locked(&mut guard);
            drop(guard);
            self.bump_rev();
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
            drop(guard);
            self.bump_rev();
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hive_auth::NodeRole;

    fn temp_store_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ax-notify-{tag}-{}.json", Uuid::new_v4().simple()))
    }

    #[test]
    fn parse_body_supports_json_defaults_and_plain_text() {
        let j =
            NotifyPayload::parse_body(r#"{"title":"Alert","body":"disk 95%","severity":"warn"}"#);
        assert_eq!(j.title, "Alert");
        assert_eq!(j.body, "disk 95%");
        assert_eq!(j.severity, "warn");

        let j_min = NotifyPayload::parse_body(r#"{"body":"first line\nsecond line"}"#);
        assert_eq!(j_min.title, "first line");
        assert_eq!(j_min.severity, "info");

        let plain = NotifyPayload::parse_body("Build finished\nAll green");
        assert_eq!(plain.title, "Build finished");
        assert_eq!(plain.body, "Build finished\nAll green");
        assert_eq!(plain.severity, "info");
    }

    #[test]
    fn from_caller_stamps_cryptographic_provenance_and_untrusted_tags() {
        let local = NotificationRecord::from_caller(
            &VerifiedCaller::LocalAdmin,
            NotifyPayload::parse_body("local note"),
        );
        assert_eq!(local.trust, "local");
        assert_eq!(local.from_role, "local_admin");

        let debug_peer = VerifiedCaller::RemoteNode {
            node_id: "feishu-bot".into(),
            key_fp: "deadbeef".into(),
            cert_serial: 1,
            role: NodeRole::Worker,
            tags: vec!["debug".into()],
        };
        let rec = NotificationRecord::from_caller(
            &debug_peer,
            NotifyPayload {
                title: "Report".into(),
                body: "details".into(),
                severity: "ERROR".into(),
                level: "interrupt".into(),
                bot_id: Some("ops-watchdog".into()),
                request_id: Some("req_1234".into()),
            },
        );
        assert_eq!(rec.from_node, "feishu-bot");
        assert_eq!(rec.trust, "untrusted_report");
        assert_eq!(rec.severity, "error");
        assert_eq!(rec.level, "interrupt");
        assert_eq!(rec.bot_id.as_deref(), Some("ops-watchdog"));
        assert_eq!(rec.request_id.as_deref(), Some("req_1234"));
        assert!(!rec.read);
    }

    #[test]
    fn notification_store_persists_reloads_acks_deletes_and_caps_capacity() {
        let path = temp_store_path("lifecycle");
        let store = NotificationStore::open(Some(path.clone()));
        let r1 = store.push(NotificationRecord::from_caller(
            &VerifiedCaller::LocalAdmin,
            NotifyPayload::parse_body("first"),
        ));
        let r2 = store.push(NotificationRecord::from_caller(
            &VerifiedCaller::LocalAdmin,
            NotifyPayload::parse_body("second"),
        ));
        assert_eq!(store.unread_count(), 2);

        // Fresh handle reloads from disk cleanly.
        let reloaded = NotificationStore::open(Some(path.clone()));
        assert_eq!(reloaded.list(false).len(), 2);
        assert_eq!(reloaded.list(false)[0].id, r2.id);

        assert_eq!(reloaded.ack(&r1.id), 1);
        assert_eq!(reloaded.ack(&r1.id), 0); // idempotent
        assert_eq!(reloaded.unread_count(), 1);
        assert_eq!(reloaded.ack("all"), 1);
        assert_eq!(reloaded.unread_count(), 0);

        assert_eq!(reloaded.delete(&r1.id), 1);
        assert_eq!(reloaded.list(false).len(), 1);
        assert_eq!(reloaded.delete("all"), 1);
        assert!(reloaded.list(false).is_empty());

        // Enforce MAX_NOTIFICATIONS cap.
        for i in 0..(MAX_NOTIFICATIONS + 15) {
            store.push(NotificationRecord::from_caller(
                &VerifiedCaller::LocalAdmin,
                NotifyPayload::parse_body(&format!("msg-{i}")),
            ));
        }
        assert_eq!(store.list(false).len(), MAX_NOTIFICATIONS);

        let _ = fs::remove_file(&path);
    }
}
