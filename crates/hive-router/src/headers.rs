//! Parsing and encoding of `Anix-X-*` routing headers inside `MaildirHeaders.extra`.

use alloc::{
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
            Self::Capability(cap) => cap.as_str(),
            Self::Swarm(topic) => topic.as_str(),
        }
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

        Ok(Self {
            target,
            hop_limit,
            route_path,
            budget,
            trace_id,
            attempt,
            exclude,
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
    }
}

fn parse_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}
