//! Persistent sender-side cross-node `send` outbox (`<data_dir>/send_outbox/*.json`).
//!
//! Protects asynchronous cross-node sends (`wait_s == 0`, non-SSE) on
//! `POST /api/nodes/{node}/api/sessions/{id}/send` and `POST /api/cluster/bots/send`
//! (plus `/api/nodes/{node}/api/bots/{id}/send`) against target-node restart windows and
//! sender restarts:
//! - Injects/reuses a stable idempotency key (`message_id` + `dedup_key` for Bots) BEFORE the
//!   first attempt so retries are 100% deduplicated at the receiver.
//! - On transient failures (`502`/`503`/`504`, TCP/Relay disconnect, node briefly absent from
//!   Hive mesh), atomically persists `SendOutboxEntry` and returns `202 Accepted`.
//! - Background flusher loads surviving files on daemon startup, retries with bounded exponential
//!   backoff (`1s → 2s → 4s → 8s → 15s → 30s`, TTL `30m`), and wakes immediately on Hive mesh
//!   topology/reconnect events (`mesh_shared.sse_tx`) so restarted peers receive queued messages
//!   within ~1 second of rejoining.

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use uuid::Uuid;
use workbench_proto::{now_unix_secs, write_file_atomic_0600};

use super::{AppState, call_remote_node_http, is_hop_by_hop_hdr};

/// Maximum age before an undelivered cross-node outbox message expires and is dropped (30 min).
pub const SEND_OUTBOX_TTL_SECS: i64 = 1800;

/// Short exponential backoff schedule (seconds), capped at 30s.
pub const SEND_OUTBOX_BACKOFF_SECS: &[i64] = &[1, 2, 4, 8, 15, 30];

/// Process-global wakeup signal for the cross-node `send` outbox background flusher.
pub(super) fn send_outbox_notify() -> &'static Notify {
    static NOTIFY: OnceLock<Notify> = OnceLock::new();
    NOTIFY.get_or_init(Notify::new)
}

pub(super) fn backoff_secs_for_attempt(attempts: u32) -> i64 {
    let idx = attempts
        .saturating_sub(1)
        .min((SEND_OUTBOX_BACKOFF_SECS.len() - 1) as u32) as usize;
    SEND_OUTBOX_BACKOFF_SECS[idx]
}

/// Durable outbox entry persisted at `<data_dir>/send_outbox/<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOutboxEntry {
    pub id: String,
    pub target_node: String,
    /// Upstream path relative to `/v1/workbench/` (e.g. `api/sessions/s-xxx/send` or `api/bots/foo/send`).
    pub api_path: String,
    pub message_id: String,
    pub payload_json: Vec<u8>,
    #[serde(default)]
    pub forward_headers: Vec<(String, String)>,
    #[serde(default)]
    pub human_ingress: bool,
    pub created_at_unix: i64,
    #[serde(default)]
    pub attempts: u32,
    pub next_retry_at_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Disk-backed atomic store for `<data_dir>/send_outbox/*.json`.
#[derive(Debug, Clone)]
pub struct SendOutboxStore {
    dir: PathBuf,
}

impl SendOutboxStore {
    pub fn open(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn entry_path(&self, id: &str) -> Result<PathBuf, String> {
        let clean = id.trim();
        if clean.is_empty()
            || !clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!("invalid outbox entry id `{id}`"));
        }
        Ok(self.dir.join(format!("{clean}.json")))
    }

    pub fn enqueue(&self, entry: &SendOutboxEntry) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.dir)
            .map_err(|e| format!("failed creating send_outbox dir: {e}"))?;
        let path = self.entry_path(&entry.id)?;
        let bytes = serde_json::to_vec_pretty(entry)
            .map_err(|e| format!("failed encoding send_outbox entry: {e}"))?;
        write_file_atomic_0600(&path, &bytes)
            .map_err(|e| format!("failed persisting send_outbox entry: {e}"))?;
        send_outbox_notify().notify_one();
        Ok(path)
    }

    pub fn update(&self, entry: &SendOutboxEntry) -> Result<(), String> {
        let path = self.entry_path(&entry.id)?;
        let bytes = serde_json::to_vec_pretty(entry)
            .map_err(|e| format!("failed encoding send_outbox update: {e}"))?;
        write_file_atomic_0600(&path, &bytes)
            .map_err(|e| format!("failed updating send_outbox entry: {e}"))
    }

    pub fn remove(&self, id: &str) {
        if let Ok(path) = self.entry_path(id) {
            let _ = fs::remove_file(path);
        }
    }

    pub fn load_all(&self) -> Vec<SendOutboxEntry> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read(&path)
                && let Ok(parsed) = serde_json::from_slice::<SendOutboxEntry>(&raw)
            {
                out.push(parsed);
            }
        }
        out.sort_by(|a, b| {
            a.created_at_unix
                .cmp(&b.created_at_unix)
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteSendOutcome {
    Delivered,
    TransientFailure,
    PermanentFailure,
}

/// Returns `true` when a transport-layer error string reflects a restart/reconnect transient
/// window where persisting into `send_outbox` and retrying is safe and desirable.
pub(super) fn is_transient_remote_send_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("unreachable")
        || lower.contains("not found in hive mesh")
        || lower.contains("not found or unreachable")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("channel closed")
        || lower.contains("connection closed")
        || lower.contains("cannot connect")
        || lower.contains("failed connecting")
        || lower.contains("relay tunnel")
        || lower.contains("handshake")
        || lower.contains("peer offline")
        || lower.contains("not connected")
        || lower.contains("request failed")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
}

/// Classify an upstream HTTP status + body into `Delivered` (delete), `TransientFailure` (keep &
/// retry), or `PermanentFailure` (warn & delete immediately so bad payloads never loop forever).
pub(super) fn classify_remote_send_status(status: StatusCode, body: &[u8]) -> RemoteSendOutcome {
    if status.is_success() {
        return RemoteSendOutcome::Delivered;
    }
    if matches!(
        status,
        StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
            | StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
    ) || status.is_server_error()
    {
        return RemoteSendOutcome::TransientFailure;
    }
    if status == StatusCode::NOT_FOUND {
        let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
        if lower.contains("not found in hive mesh")
            || lower.contains("not found or unreachable in hive mesh")
            || lower.contains("peer offline")
            || lower.contains("is unreachable")
        {
            return RemoteSendOutcome::TransientFailure;
        }
    }
    RemoteSendOutcome::PermanentFailure
}

/// Inspect an outbound JSON send body for asynchronous (`wait_s == 0`, non-SSE) eligibility and
/// ensure a stable idempotency key (`message_id`, plus `dedup_key` for Bot sends) is stamped
/// BEFORE the very first network attempt.
///
/// Returns `None` if the request is synchronous (`wait_s > 0`), SSE-streaming (`stream == true`),
/// or not a JSON object.
pub(super) fn ensure_payload_idempotency_key(
    body: &[u8],
    is_bot_send: bool,
) -> Option<(String, Vec<u8>)> {
    let mut val: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = val.as_object_mut()?;
    let wait_s = obj.get("wait_s").and_then(|v| v.as_u64()).unwrap_or(0);
    if wait_s > 0 {
        return None;
    }
    if obj.get("stream").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }

    let existing_mid = obj
        .get("message_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("client_message_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned);
    let message_id = existing_mid.unwrap_or_else(|| {
        let raw = Uuid::new_v4().simple().to_string();
        format!("pm_{}", &raw[..12])
    });
    obj.insert("message_id".to_owned(), serde_json::json!(message_id));

    if is_bot_send {
        let has_dedup = obj
            .get("dedup_key")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_dedup {
            obj.insert(
                "dedup_key".to_owned(),
                serde_json::json!(format!("bot-send:{message_id}")),
            );
        }
    }

    let encoded = serde_json::to_vec(&val).ok()?;
    Some((message_id, encoded))
}

/// Extract safe forwarded HTTP headers for an outbox entry (stripping hop-by-hop and spoofing
/// headers while preserving content-type & caller context).
pub(super) fn extract_safe_forward_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut has_ct = false;
    for (name, val) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop_hdr(name)
            || *name == header::HOST
            || *name == header::AUTHORIZATION
            || *name == header::CONTENT_LENGTH
            || lower == "x-hive-token"
            || lower == "x-anix-verified-caller"
            || lower == "x-anix-verified-role"
            || lower == "x-anix-ingress"
            || lower == "x-anix-acl-plugin-access"
            || lower.starts_with("x-anix-plugin-")
            || lower == "x-anix-caller"
        {
            continue;
        }
        if let Ok(vs) = val.to_str() {
            if lower == "content-type" {
                has_ct = true;
            }
            out.push((name.as_str().to_owned(), vs.to_owned()));
        }
    }
    if !has_ct {
        out.push(("content-type".to_owned(), "application/json".to_owned()));
    }
    out
}

pub(super) fn build_header_map(pairs: &[(String, String)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.append(hn, hv);
        }
    }
    if !map.contains_key(header::CONTENT_TYPE) {
        map.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    map
}

/// Persist a transiently-failed cross-node async `send` into `<data_dir>/send_outbox/` and
/// synthesize the canonical `202 Accepted` response payload.
#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_remote_send_outbox(
    state: &AppState,
    target_node: &str,
    api_path: &str,
    message_id: &str,
    payload_json: Vec<u8>,
    forward_headers: Vec<(String, String)>,
    human_ingress: bool,
    err_reason: String,
    extra_fields: Option<serde_json::Map<String, serde_json::Value>>,
) -> Response {
    let now = now_unix_secs();
    let outbox_id = format!("obx_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let entry = SendOutboxEntry {
        id: outbox_id.clone(),
        target_node: target_node.to_owned(),
        api_path: api_path.trim_start_matches('/').to_owned(),
        message_id: message_id.to_owned(),
        payload_json,
        forward_headers,
        human_ingress,
        created_at_unix: now,
        attempts: 1,
        next_retry_at_unix: now + backoff_secs_for_attempt(1),
        last_error: Some(err_reason),
    };
    let store = SendOutboxStore::open(state.engine.data_dir().join("send_outbox"));
    if let Err(err) = store.enqueue(&entry) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("remote node `{target_node}` unavailable and outbox persistence failed: {err}")
            })),
        )
            .into_response();
    }

    let mut body = serde_json::Map::new();
    body.insert("ok".to_owned(), serde_json::json!(true));
    body.insert("queued_outbox".to_owned(), serde_json::json!(true));
    body.insert("outbox_id".to_owned(), serde_json::json!(outbox_id));
    body.insert("message_id".to_owned(), serde_json::json!(message_id));
    body.insert(
        "status".to_owned(),
        serde_json::json!("queued_for_redelivery"),
    );
    body.insert("target_node".to_owned(), serde_json::json!(target_node));
    if let Some(extra) = extra_fields {
        for (k, v) in extra {
            body.entry(k).or_insert(v);
        }
    }
    (StatusCode::ACCEPTED, Json(serde_json::Value::Object(body))).into_response()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendOutboxFlushReport {
    pub delivered: usize,
    pub retried_transient: usize,
    pub dropped_permanent: usize,
    pub expired: usize,
    pub deferred: usize,
    pub next_due_in_secs: Option<u64>,
}

/// Execute one bounded flush sweep over `store`, using an injectable async delivery function for
/// deterministic unit testing without real sockets.
pub(super) async fn flush_send_outbox_once_with<F, Fut>(
    store: &SendOutboxStore,
    now_unix: i64,
    force_due: bool,
    mut deliver: F,
) -> SendOutboxFlushReport
where
    F: FnMut(&SendOutboxEntry) -> Fut,
    Fut: Future<Output = Result<(StatusCode, Vec<u8>), String>>,
{
    let mut report = SendOutboxFlushReport::default();
    let entries = store.load_all();
    let mut earliest_next: Option<i64> = None;

    for mut entry in entries {
        if now_unix.saturating_sub(entry.created_at_unix) > SEND_OUTBOX_TTL_SECS {
            eprintln!(
                "  warn: send_outbox `{}` -> `{}` (`{}`) expired after {}s; dropping",
                entry.id, entry.target_node, entry.api_path, SEND_OUTBOX_TTL_SECS
            );
            store.remove(&entry.id);
            report.expired += 1;
            continue;
        }
        if !force_due && entry.next_retry_at_unix > now_unix {
            report.deferred += 1;
            earliest_next = Some(match earliest_next {
                Some(prev) => prev.min(entry.next_retry_at_unix),
                None => entry.next_retry_at_unix,
            });
            continue;
        }

        match deliver(&entry).await {
            Ok((status, body)) => match classify_remote_send_status(status, &body) {
                RemoteSendOutcome::Delivered => {
                    store.remove(&entry.id);
                    report.delivered += 1;
                }
                RemoteSendOutcome::PermanentFailure => {
                    let snippet = String::from_utf8_lossy(&body);
                    let short: String = snippet.chars().take(180).collect();
                    eprintln!(
                        "  warn: send_outbox `{}` -> `{}` (`{}`) permanent HTTP {}: {}; dropping",
                        entry.id,
                        entry.target_node,
                        entry.api_path,
                        status.as_u16(),
                        short
                    );
                    store.remove(&entry.id);
                    report.dropped_permanent += 1;
                }
                RemoteSendOutcome::TransientFailure => {
                    entry.attempts = entry.attempts.saturating_add(1);
                    let delay = backoff_secs_for_attempt(entry.attempts);
                    entry.next_retry_at_unix = now_unix.saturating_add(delay);
                    entry.last_error = Some(format!("HTTP {}", status.as_u16()));
                    let _ = store.update(&entry);
                    report.retried_transient += 1;
                    earliest_next = Some(match earliest_next {
                        Some(prev) => prev.min(entry.next_retry_at_unix),
                        None => entry.next_retry_at_unix,
                    });
                }
            },
            Err(err) => {
                if is_transient_remote_send_error(&err) {
                    entry.attempts = entry.attempts.saturating_add(1);
                    let delay = backoff_secs_for_attempt(entry.attempts);
                    entry.next_retry_at_unix = now_unix.saturating_add(delay);
                    entry.last_error = Some(err);
                    let _ = store.update(&entry);
                    report.retried_transient += 1;
                    earliest_next = Some(match earliest_next {
                        Some(prev) => prev.min(entry.next_retry_at_unix),
                        None => entry.next_retry_at_unix,
                    });
                } else {
                    eprintln!(
                        "  warn: send_outbox `{}` -> `{}` (`{}`) non-transient error: {err}; dropping",
                        entry.id, entry.target_node, entry.api_path
                    );
                    store.remove(&entry.id);
                    report.dropped_permanent += 1;
                }
            }
        }
    }

    report.next_due_in_secs = earliest_next.map(|ts| ts.saturating_sub(now_unix).max(1) as u64);
    report
}

/// Long-running daemon background task that flushes `<data_dir>/send_outbox/*.json` with short
/// exponential backoff and immediate event-driven wakeup on Hive mesh reconnect/directory updates.
pub async fn run_send_outbox_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    let Some(hive) = state.hive.clone() else {
        return;
    };
    let store = SendOutboxStore::open(state.engine.data_dir().join("send_outbox"));
    let mut hive_sse_rx = hive.mesh_shared.sse_tx.subscribe();
    let notify = send_outbox_notify();

    // Immediately attempt any entries that survived a sender daemon restart.
    let mut force_next = true;
    while !shutdown.load(Ordering::Acquire) {
        let now = now_unix_secs();
        let hive_for_flush = hive.clone();
        let report = flush_send_outbox_once_with(&store, now, force_next, |entry| {
            let hive_call = hive_for_flush.clone();
            let node = entry.target_node.clone();
            let path = entry.api_path.clone();
            let hdrs = build_header_map(&entry.forward_headers);
            let payload = entry.payload_json.clone();
            let human = entry.human_ingress;
            async move {
                call_remote_node_http(
                    &hive_call,
                    &node,
                    "POST",
                    &path,
                    &hdrs,
                    &payload,
                    human,
                    Duration::from_secs(20),
                    1024 * 1024,
                )
                .await
                .map(|(status, _, body)| (status, body))
            }
        })
        .await;
        force_next = false;

        if report.delivered > 0 || report.expired > 0 || report.dropped_permanent > 0 {
            eprintln!(
                "◈ send_outbox sweep: delivered={} retried={} dropped_permanent={} expired={} deferred={}",
                report.delivered,
                report.retried_transient,
                report.dropped_permanent,
                report.expired,
                report.deferred
            );
        }

        let wait_secs = report.next_due_in_secs.unwrap_or(15).clamp(1, 15);
        tokio::select! {
            _ = notify.notified() => {}
            ev = hive_sse_rx.recv() => {
                match ev {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // A Hive peer reconnected or updated topology -> wake immediately without
                        // waiting out remaining backoff!
                        force_next = true;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(wait_secs)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn make_entry(id: &str, msg_id: &str, created: i64) -> SendOutboxEntry {
        SendOutboxEntry {
            id: id.to_owned(),
            target_node: "debian-dev".to_owned(),
            api_path: "api/sessions/s-target/send".to_owned(),
            message_id: msg_id.to_owned(),
            payload_json: serde_json::to_vec(&serde_json::json!({
                "text": "hello after restart",
                "message_id": msg_id,
            }))
            .unwrap(),
            forward_headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            human_ingress: false,
            created_at_unix: created,
            attempts: 1,
            next_retry_at_unix: created + 1,
            last_error: Some("HTTP 502".to_owned()),
        }
    }

    #[test]
    fn idempotency_key_injection_handles_async_sync_and_bot_send() {
        // Async session send without message_id -> stamps stable `pm_...`
        let (mid, body) =
            ensure_payload_idempotency_key(br#"{"text":"hi"}"#, false).expect("async session");
        assert!(mid.starts_with("pm_"));
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["message_id"], mid);

        // Async bot send reuses caller message_id and stamps `dedup_key`
        let (mid2, body2) = ensure_payload_idempotency_key(
            br#"{"text":"ping","message_id":"pm_existing123","wait_s":0}"#,
            true,
        )
        .expect("async bot");
        assert_eq!(mid2, "pm_existing123");
        let parsed2: serde_json::Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(parsed2["dedup_key"], "bot-send:pm_existing123");

        // Synchronous wait_s > 0 or SSE stream must NOT enter outbox
        assert!(
            ensure_payload_idempotency_key(br#"{"text":"sync","wait_s":30}"#, false).is_none()
        );
        assert!(
            ensure_payload_idempotency_key(br#"{"text":"sse","stream":true}"#, false).is_none()
        );
    }

    #[tokio::test]
    async fn outbox_persists_retries_survives_sender_restart_and_prunes_permanent_or_expired() {
        let tmp = std::env::temp_dir().join(format!(
            "ax-send-outbox-{}",
            Uuid::new_v4().simple()
        ));
        let store = SendOutboxStore::open(tmp.join("send_outbox"));
        let t0 = 1_800_000_000i64;

        // 1. Enqueue entry that initially sees transient 502 + offline error, then succeeds on retry.
        let e1 = make_entry("obx_transient1", "pm_same_key_1", t0);
        store.enqueue(&e1).unwrap();

        let seen_msg_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let call_n = Arc::new(AtomicUsize::new(0));

        // Pass 1 (t0 + 1): upstream returns 502 Bad Gateway -> stays on disk, attempts=2, backoff=2s.
        let r1 = flush_send_outbox_once_with(&store, t0 + 1, false, |entry| {
            let ids = Arc::clone(&seen_msg_ids);
            let n = Arc::clone(&call_n);
            let body = entry.payload_json.clone();
            async move {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                ids.lock()
                    .unwrap()
                    .push(v["message_id"].as_str().unwrap().to_owned());
                n.fetch_add(1, Ordering::SeqCst);
                Ok((StatusCode::BAD_GATEWAY, b"restarting".to_vec()))
            }
        })
        .await;
        assert_eq!(r1.retried_transient, 1);
        assert_eq!(r1.delivered, 0);
        assert_eq!(store.load_all().len(), 1);
        assert_eq!(store.load_all()[0].attempts, 2);
        assert_eq!(store.load_all()[0].next_retry_at_unix, t0 + 3);

        // Pass 2 (t0 + 2, before next_retry_at_unix, force_due=false): deferred without calling transport.
        let r_def = flush_send_outbox_once_with(&store, t0 + 2, false, |_| async {
            panic!("should be deferred")
        })
        .await;
        assert_eq!(r_def.deferred, 1);

        // Simulate SENDER RESTART: open a brand-new `SendOutboxStore` pointing at the same dir,
        // and simulate Hive reconnect wakeup (`force_due = true`) -> delivers 200 OK & deletes file!
        let restarted_store = SendOutboxStore::open(tmp.join("send_outbox"));
        assert_eq!(restarted_store.load_all().len(), 1);
        let r2 = flush_send_outbox_once_with(&restarted_store, t0 + 2, true, |entry| {
            let ids = Arc::clone(&seen_msg_ids);
            let body = entry.payload_json.clone();
            async move {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                ids.lock()
                    .unwrap()
                    .push(v["message_id"].as_str().unwrap().to_owned());
                Ok((
                    StatusCode::OK,
                    br#"{"ok":true,"deduplicated":true}"#.to_vec(),
                ))
            }
        })
        .await;
        assert_eq!(r2.delivered, 1);
        assert!(
            restarted_store.load_all().is_empty(),
            "delivered entry must be removed from disk"
        );
        // Both attempts carried the exact same stable idempotency key!
        assert_eq!(
            *seen_msg_ids.lock().unwrap(),
            vec!["pm_same_key_1".to_owned(), "pm_same_key_1".to_owned()]
        );

        // 2. Permanent 404 (session not found) & 400 (bad request) must drop immediately without looping!
        restarted_store
            .enqueue(&make_entry("obx_perm404", "pm_perm404", t0))
            .unwrap();
        restarted_store
            .enqueue(&make_entry("obx_mesh404", "pm_mesh404", t0))
            .unwrap();
        restarted_store
            .enqueue(&make_entry(
                "obx_expired",
                "pm_expired",
                t0 - SEND_OUTBOX_TTL_SECS - 10,
            ))
            .unwrap();

        let r3 = flush_send_outbox_once_with(&restarted_store, t0 + 10, true, |entry| {
            let id = entry.id.clone();
            async move {
                if id == "obx_perm404" {
                    Ok((
                        StatusCode::NOT_FOUND,
                        br#"{"ok":false,"error":"session s-dead not found"}"#.to_vec(),
                    ))
                } else {
                    Ok((
                        StatusCode::NOT_FOUND,
                        br#"{"ok":false,"error":"remote node `debian-dev` not found in Hive mesh"}"#
                            .to_vec(),
                    ))
                }
            }
        })
        .await;
        assert_eq!(r3.expired, 1, "TTL>30m entry must be expired and removed");
        assert_eq!(
            r3.dropped_permanent, 1,
            "permanent session 404 must be removed immediately"
        );
        assert_eq!(
            r3.retried_transient, 1,
            "mesh-not-found 404 must be treated as transient and retained for retry"
        );
        let remaining = restarted_store.load_all();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "obx_mesh404");

        let _ = fs::remove_dir_all(&tmp);
    }
}
