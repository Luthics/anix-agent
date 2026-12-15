//! Pure `no_std + alloc` shared helpers for Hive edge nodes (Android, ESP32, and Relay clients).

use alloc::borrow::ToOwned;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Persisted ML-DSA-65 + ML-KEM-768 seed envelope stored on edge devices.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentitySeedDisk {
    pub version: u8,
    pub sign_seed_b64: String,
    pub kem_seed_b64: String,
}

/// Convert `http(s)://`, `ws(s)://`, `anixh://`, `hive://`, or bare `host:port` into an
/// `http(s)://...` base URL without trailing slash.
pub fn to_http_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if let Some(rest) = trimmed
        .strip_prefix("anixh://")
        .or_else(|| trimmed.strip_prefix("hive://"))
    {
        format!("http://{rest}")
    } else {
        format!("http://{trimmed}")
    }
}

/// Convert `http(s)://`, `ws(s)://`, `anixh://`, `hive://`, or bare `host:port` into a
/// canonical Relay WebSocket URI (`ws(s)://.../v1/relay/ws[?token=...]`).
pub fn normalize_relay_ws_url(raw: &str, token: Option<&str>) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix("anixh://")
        .or_else(|| trimmed.strip_prefix("hive://"))
    {
        format!("ws://{rest}")
    } else {
        format!("ws://{trimmed}")
    };
    let endpoint = if base.ends_with("/v1/relay/ws") {
        base
    } else {
        format!("{base}/v1/relay/ws")
    };
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tok) if endpoint.contains('?') => format!("{endpoint}&token={tok}"),
        Some(tok) => format!("{endpoint}?token={tok}"),
        None => endpoint,
    }
}

/// ASCII case-insensitive URI scheme prefix strip (e.g. `strip_scheme_ci("CAP://foo", "cap://")`).
pub fn strip_scheme_ci<'a>(raw: &'a str, scheme: &str) -> Option<&'a str> {
    if raw
        .get(..scheme.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    {
        Some(&raw[scheme.len()..])
    } else {
        None
    }
}

/// Extract the capability name (without query parameters) from an `Anix-To: cap://<cap>[?...]` header.
pub fn target_cap_base(to_header: Option<&str>) -> Option<&str> {
    let raw = to_header?.trim();
    let rest = strip_scheme_ci(raw, "cap://")?;
    Some(rest.split_once('?').map(|(base, _)| base).unwrap_or(rest))
}

/// 0-LLM defense-in-depth gatekeeper rejecting misrouted `peer://<other>` or unsupported
/// `cap://<other>` / `swarm://<other>` envelopes before touching LLM inference or WAL.
pub fn validate_inbound_target(
    local_node_id: &str,
    to_header: Option<&str>,
    supported_caps: &[String],
) -> Result<(), String> {
    let Some(raw) = to_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let target = raw
        .split_once('?')
        .map(|(base, _)| base)
        .unwrap_or(raw)
        .trim();
    if let Some(peer_id) = strip_scheme_ci(target, "peer://") {
        let peer_id = peer_id.trim();
        if peer_id.eq_ignore_ascii_case(local_node_id) {
            return Ok(());
        }
        return Err(format!(
            "target peer '{peer_id}' does not match local node '{local_node_id}'"
        ));
    }
    if let Some(cap) =
        strip_scheme_ci(target, "cap://").or_else(|| strip_scheme_ci(target, "swarm://"))
    {
        let cap = cap.trim();
        let ping_cap = format!("ping.{local_node_id}");
        if cap.eq_ignore_ascii_case(&ping_cap)
            || supported_caps.iter().any(|c| c.eq_ignore_ascii_case(cap))
        {
            return Ok(());
        }
        return Err(format!("unsupported capability '{cap}' on {local_node_id}"));
    }
    Err(format!(
        "unsupported envelope target '{raw}' on {local_node_id}"
    ))
}

/// Returns `true` when an inbound envelope is a fast-path `ping` probe.
pub fn is_ping_target(local_node_id: &str, to_header: Option<&str>, body: &str) -> bool {
    let expected = format!("ping.{local_node_id}");
    let by_cap = target_cap_base(to_header).is_some_and(|cap| cap.eq_ignore_ascii_case(&expected));
    let body = body.trim();
    let by_body = body == "ping"
        || body
            .strip_prefix("ping-")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
    by_cap || by_body
}

/// Returns `true` when an inbound envelope requests a `describe.<node>` capability schema.
pub fn is_describe_target(
    local_node_id: &str,
    to_header: Option<&str>,
    control: Option<&str>,
) -> bool {
    let expected = format!("describe.{local_node_id}");
    let by_cap = target_cap_base(to_header).is_some_and(|cap| cap.eq_ignore_ascii_case(&expected));
    let by_ctl = control.is_some_and(|c| c.trim().eq_ignore_ascii_case("describe"));
    by_cap || by_ctl
}

/// Returns `true` when an inbound envelope is a direct 0-LLM `tool.<node>` invocation.
pub fn is_tool_target(local_node_id: &str, to_header: Option<&str>, control: Option<&str>) -> bool {
    let expected = format!("tool.{local_node_id}");
    let by_cap = target_cap_base(to_header).is_some_and(|cap| cap.eq_ignore_ascii_case(&expected));
    let by_ctl = control.is_some_and(|c| c.trim().eq_ignore_ascii_case("tool"));
    by_cap || by_ctl
}

/// Returns `true` when an inbound envelope carries a `cancel` control header.
pub fn is_cancel_control(control: Option<&str>) -> bool {
    control.is_some_and(|c| c.trim().eq_ignore_ascii_case("cancel"))
}

/// Strip a leading `[from=<sender>] ` attribution prefix injected by Maildir delivery.
pub fn strip_envelope_from_prefix(text: &str) -> (Option<String>, &str) {
    if let Some(rest) = text.strip_prefix("[from=")
        && let Some((sender, body)) = rest.split_once("] ")
        && !sender.is_empty()
        && !sender.chars().any(char::is_whitespace)
    {
        return (Some(sender.to_owned()), body);
    }
    (None, text)
}

/// UTF-8 safe byte truncation appending `…` when `s.len() > max_bytes`.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&s[..end]);
    out.push('…');
    out
}

/// Serialized chat message returned by edge `session_history` direct tool queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryMessage {
    pub id: u64,
    pub role: String,
    pub text: String,
    pub ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

#[derive(Deserialize)]
struct WalHistoryLine {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    turn_id: Option<u64>,
    #[serde(default)]
    role: String,
    #[serde(default)]
    ts: String,
    #[serde(default)]
    text: String,
}

/// Streaming bounded sliding-window accumulator for `session.wal.jsonl` history extraction.
#[derive(Debug)]
pub struct WalHistoryWindow {
    limit: usize,
    max_msg_bytes: usize,
    max_total_bytes: usize,
    total: usize,
    window: VecDeque<HistoryMessage>,
}

impl WalHistoryWindow {
    pub fn new(limit: usize, max_msg_bytes: usize, max_total_bytes: usize) -> Self {
        let limit = limit.max(1);
        Self {
            limit,
            max_msg_bytes,
            max_total_bytes,
            total: 0,
            window: VecDeque::with_capacity(limit),
        }
    }

    /// Parse one trimmed JSONL line from a Tree WAL and retain it if it is a non-empty user/assistant message.
    pub fn push_jsonl_line(&mut self, line_index: usize, trimmed_line: &str) {
        if trimmed_line.is_empty() {
            return;
        }
        let Ok(entry) = serde_json::from_str::<WalHistoryLine>(trimmed_line) else {
            return;
        };
        if entry.kind != "message" || (entry.role != "user" && entry.role != "assistant") {
            return;
        }
        let (from, clean_body) = if entry.role == "user" {
            strip_envelope_from_prefix(&entry.text)
        } else {
            (None, entry.text.as_str())
        };
        let body = clean_body.trim();
        if body.is_empty() {
            return;
        }
        self.total += 1;
        if self.window.len() == self.limit {
            self.window.pop_front();
        }
        let id = entry
            .id
            .or(entry.turn_id)
            .unwrap_or((line_index + 1) as u64);
        self.window.push_back(HistoryMessage {
            id,
            role: entry.role,
            text: truncate_utf8(body, self.max_msg_bytes),
            ts: entry.ts,
            from,
        });
    }

    /// Enforce total payload budget (dropping oldest messages first) and return the standard JSON response.
    pub fn finish_json(mut self, session_id: &str) -> Value {
        let mut est_bytes: usize = self
            .window
            .iter()
            .map(|m| m.text.len() + m.ts.len() + m.from.as_ref().map_or(0, String::len) + 96)
            .sum();
        while self.window.len() > 1 && est_bytes > self.max_total_bytes {
            if let Some(dropped) = self.window.pop_front() {
                est_bytes = est_bytes.saturating_sub(
                    dropped.text.len()
                        + dropped.ts.len()
                        + dropped.from.as_ref().map_or(0, String::len)
                        + 96,
                );
            }
        }
        let messages: Vec<HistoryMessage> = self.window.into_iter().collect();
        json!({
            "ok": true,
            "session_id": session_id,
            "total": self.total,
            "messages": messages,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn normalizes_http_and_ws_endpoints() {
        assert_eq!(
            to_http_base("wss://relay.example.com/"),
            "https://relay.example.com"
        );
        assert_eq!(
            to_http_base("anixh://10.0.0.2:7777/"),
            "http://10.0.0.2:7777"
        );
        assert_eq!(
            normalize_relay_ws_url("https://relay.example.com/", Some("secret")),
            "wss://relay.example.com/v1/relay/ws?token=secret"
        );
        assert_eq!(
            normalize_relay_ws_url("hive://127.0.0.1:7777/v1/relay/ws", None),
            "ws://127.0.0.1:7777/v1/relay/ws"
        );
    }

    #[test]
    fn validates_inbound_targets_and_fast_paths() {
        let caps = vec!["esp32s3".into(), "describe.esp1".into(), "tool.esp1".into()];
        assert!(validate_inbound_target("esp1", Some("peer://esp1"), &caps).is_ok());
        assert!(validate_inbound_target("esp1", Some("peer://other"), &caps).is_err());
        assert!(validate_inbound_target("esp1", Some("cap://ping.esp1?t=1"), &caps).is_ok());
        assert!(validate_inbound_target("esp1", Some("cap://exec.esp1"), &caps).is_err());
        assert!(is_ping_target("esp1", None, "ping-12345"));
        assert!(is_describe_target(
            "esp1",
            Some("cap://describe.esp1"),
            None
        ));
        assert!(is_tool_target("esp1", None, Some("tool")));
        assert!(is_cancel_control(Some("CANCEL")));
        // Non-ASCII target string whose UTF-8 bytes cross scheme length must return None cleanly.
        assert_eq!(strip_scheme_ci("中文的协议", "cap://"), None);
        assert_eq!(
            strip_scheme_ci("CAP://ping.esp1", "cap://"),
            Some("ping.esp1")
        );
    }

    #[test]
    fn wal_history_window_strips_from_and_enforces_budget() {
        let mut w = WalHistoryWindow::new(2, 16, 1024);
        w.push_jsonl_line(
            0,
            r#"{"type":"message","id":1,"role":"user","ts":"t1","text":"[from=mac] hello world"}"#,
        );
        w.push_jsonl_line(
            1,
            r#"{"type":"message","id":2,"role":"assistant","ts":"t2","text":"你好世界，这是一条很长的消息"}"#,
        );
        let out = w.finish_json("s1");
        assert_eq!(out["total"], 2);
        assert_eq!(out["messages"][0]["from"], "mac");
        assert_eq!(out["messages"][0]["text"], "hello world");
        assert!(out["messages"][1]["text"].as_str().unwrap().ends_with('…'));
    }
}
