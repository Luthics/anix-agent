//! Parsing and encoding of `Anix-X-*` routing headers inside `MaildirHeaders.extra`.

use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};

use crate::envelope::MaildirHeaders;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default remaining hops when `Anix-X-Hop-Limit` is omitted by the caller.
pub const DEFAULT_HOP_LIMIT: u8 = 4;
/// Hard ceiling for `Anix-X-Hop-Limit` to guard against pathological forwarding loops.
pub const MAX_HOP_LIMIT: u8 = 16;

pub const KEY_TO: &str = "to";
pub const KEY_HOP_LIMIT: &str = "hop-limit";
pub const KEY_ROUTE_PATH: &str = "route-path";
pub const KEY_BUDGET: &str = "budget";
pub const KEY_TRACE_ID: &str = "trace-id";
pub const KEY_ATTEMPT: &str = "attempt";
pub const KEY_EXCLUDE: &str = "exclude";
pub const KEY_MSG_KIND: &str = "msg-kind";
pub const KEY_IDEMPOTENCY_KEY: &str = "idempotency-key";
pub const KEY_CANCEL_TARGET: &str = "cancel-target";

/// Envelope semantics carried in `Anix-X-Msg-Kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    #[default]
    Request,
    Reply,
    Progress,
    Cancel,
}

impl MessageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Reply => "reply",
            Self::Progress => "progress",
            Self::Cancel => "cancel",
        }
    }

    pub fn from_headers(headers: &MaildirHeaders) -> Self {
        match headers
            .extra
            .get(KEY_MSG_KIND)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("reply") => Self::Reply,
            Some("progress") => Self::Progress,
            Some("cancel") => Self::Cancel,
            _ => Self::Request,
        }
    }
}

/// Logical mesh address parsed from `Anix-X-To`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum LogicalTarget {
    /// Unicast to a specific node ID (`peer://<node_id>`).
    Peer(String),
    /// Anycast to the highest-scoring peer matching a capability (`cap://<capability>`).
    Capability(String),
    /// Multicast / swarm topic (`swarm://<topic>`).
    Swarm(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TargetError {
    #[error("missing `Anix-X-To` routing header")]
    MissingTarget,
    #[error("invalid `Anix-X-To` URI `{0}` (expected `peer://`, `cap://`, or `swarm://`)")]
    InvalidTarget(String),
}

impl LogicalTarget {
    pub fn parse(raw: &str) -> Result<Self, TargetError> {
        let trimmed = raw.trim();
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return Err(TargetError::InvalidTarget(trimmed.to_string()));
        };
        let rest = rest.trim();
        if rest.is_empty() {
            return Err(TargetError::InvalidTarget(trimmed.to_string()));
        }
        match scheme.to_ascii_lowercase().as_str() {
            "peer" => Ok(Self::Peer(rest.to_string())),
            "cap" => Ok(Self::Capability(rest.to_ascii_lowercase())),
            "swarm" => Ok(Self::Swarm(rest.to_ascii_lowercase())),
            _ => Err(TargetError::InvalidTarget(trimmed.to_string())),
        }
    }

    pub fn to_uri(&self) -> String {
        match self {
            Self::Peer(id) => format!("peer://{id}"),
            Self::Capability(cap) => format!("cap://{cap}"),
            Self::Swarm(topic) => format!("swarm://{topic}"),
        }
    }

    /// Key used to index per-capability pheromone weights.
    pub fn pheromone_key(&self) -> &str {
        match self {
            Self::Peer(id) => id.as_str(),
            Self::Capability(cap) => cap.split_once('?').map(|(base, _)| base).unwrap_or(cap),
            Self::Swarm(topic) => topic.split_once('?').map(|(base, _)| base).unwrap_or(topic),
        }
    }

    /// If this target addresses a specific node (rather than a multi-node capability pool),
    /// return that target node ID.
    ///
    /// Node-pinned targets (`peer://<node>` and builtin per-node capabilities `ping.<node>`,
    /// `exec.<node>`, `notify.<node>`, `hitl.<node>`, `describe.<node>`, `tool.<node>`, and `spawn.<node>`
    /// excluding the generic pool `spawn.agent`) route deterministically to that exact node
    /// and never detour through unrelated peers or failover on application exit codes.
    pub fn pinned_node(&self) -> Option<&str> {
        match self {
            Self::Peer(id) => Some(id.as_str()),
            Self::Capability(raw) => {
                let base = raw.split_once('?').map(|(b, _)| b).unwrap_or(raw.as_str());
                let (prefix, suffix) = base.split_once('.')?;
                if suffix.is_empty() {
                    return None;
                }
                match prefix {
                    "ping" | "exec" | "notify" | "hitl" | "describe" | "tool" => Some(suffix),
                    "spawn" if !suffix.eq_ignore_ascii_case("agent") => Some(suffix),
                    _ => None,
                }
            }
            Self::Swarm(_) => None,
        }
    }

    /// Split a capability/swarm target such as `rust.build?os=linux&tolerate=prod:NoSchedule`
    /// into `(base_capability, label_selectors, tolerations)`.
    pub fn parse_selectors(&self) -> (&str, BTreeMap<String, String>, Vec<String>) {
        let raw = match self {
            Self::Peer(id) => return (id.as_str(), BTreeMap::new(), Vec::new()),
            Self::Capability(s) | Self::Swarm(s) => s.as_str(),
        };
        let Some((base, query)) = raw.split_once('?') else {
            return (raw, BTreeMap::new(), Vec::new());
        };
        let mut selectors = BTreeMap::new();
        let mut tolerations = Vec::new();
        for pair in query.split('&') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            if let Some((k, v)) = pair.split_once('=') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim();
                if k.is_empty() || v.is_empty() {
                    continue;
                }
                if k == "tolerate" || k == "toleration" {
                    for t in v.split(',') {
                        let t = t.trim();
                        if !t.is_empty() {
                            tolerations.push(t.to_string());
                        }
                    }
                } else {
                    selectors.insert(k, v.to_string());
                }
            }
        }
        (base, selectors, tolerations)
    }
}

/// Structured Layer 4 routing metadata extracted from `MaildirHeaders.extra`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingMeta {
    pub target: LogicalTarget,
    pub hop_limit: u8,
    pub route_path: Vec<String>,
    pub budget: Option<u64>,
    pub trace_id: Option<String>,
    pub attempt: u8,
    pub exclude: Vec<String>,
    pub idempotency_key: Option<String>,
}

impl RoutingMeta {
    pub fn from_headers(headers: &MaildirHeaders) -> Result<Self, TargetError> {
        let raw_to = headers
            .extra
            .get(KEY_TO)
            .ok_or(TargetError::MissingTarget)?;
        let target = LogicalTarget::parse(raw_to)?;

        let hop_limit = headers
            .extra
            .get(KEY_HOP_LIMIT)
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(DEFAULT_HOP_LIMIT)
            .min(MAX_HOP_LIMIT);

        let route_path = headers
            .extra
            .get(KEY_ROUTE_PATH)
            .map(|v| parse_csv(v))
            .unwrap_or_default();

        let budget = headers
            .extra
            .get(KEY_BUDGET)
            .and_then(|v| v.trim().parse::<u64>().ok());

        let trace_id = headers
            .extra
            .get(KEY_TRACE_ID)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let attempt = headers
            .extra
            .get(KEY_ATTEMPT)
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(0);

        let exclude = headers
            .extra
            .get(KEY_EXCLUDE)
            .map(|v| parse_csv(v))
            .unwrap_or_default();

        let idempotency_key = headers
            .extra
            .get(KEY_IDEMPOTENCY_KEY)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        Ok(Self {
            target,
            hop_limit,
            route_path,
            budget,
            trace_id,
            attempt,
            exclude,
            idempotency_key,
        })
    }

    pub fn write_to_headers(&self, headers: &mut MaildirHeaders) {
        headers.extra.insert(KEY_TO.into(), self.target.to_uri());
        headers
            .extra
            .insert(KEY_HOP_LIMIT.into(), self.hop_limit.to_string());
        if !self.route_path.is_empty() {
            headers
                .extra
                .insert(KEY_ROUTE_PATH.into(), self.route_path.join(","));
        } else {
            headers.extra.remove(KEY_ROUTE_PATH);
        }
        if let Some(budget) = self.budget {
            headers.extra.insert(KEY_BUDGET.into(), budget.to_string());
        }
        if let Some(ref tid) = self.trace_id {
            headers.extra.insert(KEY_TRACE_ID.into(), tid.clone());
        }
        headers
            .extra
            .insert(KEY_ATTEMPT.into(), self.attempt.to_string());
        if !self.exclude.is_empty() {
            headers
                .extra
                .insert(KEY_EXCLUDE.into(), self.exclude.join(","));
        } else {
            headers.extra.remove(KEY_EXCLUDE);
        }
        if let Some(ref key) = self.idempotency_key {
            headers
                .extra
                .insert(KEY_IDEMPOTENCY_KEY.into(), key.clone());
        }
    }
}

fn parse_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn logical_target_parses_all_schemes_and_rejects_malformed() {
        assert_eq!(
            LogicalTarget::parse("peer://mac-1").unwrap(),
            LogicalTarget::Peer("mac-1".into())
        );
        assert_eq!(
            LogicalTarget::parse("CAP://Code.Review?os=macos").unwrap(),
            LogicalTarget::Capability("code.review?os=macos".into())
        );
        assert_eq!(
            LogicalTarget::parse("cap://code.review?os=macos")
                .unwrap()
                .pheromone_key(),
            "code.review"
        );
        assert_eq!(
            LogicalTarget::parse("swarm://ci-alerts").unwrap(),
            LogicalTarget::Swarm("ci-alerts".into())
        );

        assert!(LogicalTarget::parse("http://bad").is_err());
        assert!(LogicalTarget::parse("peer://").is_err());
        assert!(LogicalTarget::parse("missing-scheme").is_err());
    }

    #[test]
    fn routing_headers_roundtrip_and_clamp_hop_limit() {
        let mut h = MaildirHeaders::default();
        h.extra.insert(KEY_TO.into(), "cap://exec.linux".into());
        h.extra.insert(KEY_HOP_LIMIT.into(), "99".into());
        h.extra
            .insert(KEY_ROUTE_PATH.into(), "node-a, node-b".into());
        h.extra.insert(KEY_EXCLUDE.into(), "bad-node".into());
        h.extra.insert(KEY_ATTEMPT.into(), "2".into());
        h.extra.insert(KEY_TRACE_ID.into(), "tr-1".into());
        h.extra.insert(KEY_IDEMPOTENCY_KEY.into(), "idem-1".into());

        let parsed = RoutingMeta::from_headers(&h).expect("parse RoutingMeta");
        assert_eq!(parsed.hop_limit, MAX_HOP_LIMIT);
        assert_eq!(parsed.route_path, vec!["node-a", "node-b"]);
        assert_eq!(parsed.exclude, vec!["bad-node"]);
        assert_eq!(parsed.attempt, 2);

        let mut h2 = MaildirHeaders::default();
        parsed.write_to_headers(&mut h2);
        let reparsed = RoutingMeta::from_headers(&h2).expect("reparse RoutingMeta");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn message_kind_defaults_to_request_and_parses_variants() {
        let mut h = MaildirHeaders::default();
        assert_eq!(MessageKind::from_headers(&h), MessageKind::Request);
        for (raw, expected) in [
            ("reply", MessageKind::Reply),
            ("PROGRESS", MessageKind::Progress),
            ("cancel", MessageKind::Cancel),
            ("unknown", MessageKind::Request),
        ] {
            h.extra.insert(KEY_MSG_KIND.into(), raw.into());
            assert_eq!(MessageKind::from_headers(&h), expected);
        }
    }
}
