//! Peer capability cards and matching semantics.

use alloc::{collections::BTreeMap, string::String, vec::Vec};

use crate::endpoint::Endpoint;
use serde::{Deserialize, Serialize};

/// Declarative capability card for a Hive peer (local agent, ACP bridge, or remote relay).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCard {
    /// Unique logical node ID (e.g. `rust-auditor-a`, `tokyo-gpu-gw`).
    pub id: String,
    /// Physical transport endpoint (`maildir://...`, `http://...`, `quic://...`, etc.).
    pub endpoint: Endpoint,
    /// Advertised capability patterns (exact e.g. `rust.audit` or wildcard e.g. `rust.*`, `*`).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Key-value node/agent labels for K8s-style scheduling (e.g. `os=macos`, `gpu=m3`, `env=dev`).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Scheduling taints (e.g. `prod:NoSchedule`) that callers must explicitly tolerate.
    #[serde(default)]
    pub taints: Vec<String>,
    /// Whether this peer acts as a transit gateway capable of forwarding unknown targets.
    #[serde(default)]
    pub is_relay: bool,
    /// Relative cost tier (`0` = free/local, `1` = cheap, `2` = medium, `3+` = expensive).
    #[serde(default = "default_cost_tier")]
    pub cost_tier: u8,
    /// Soft concurrency limit used for load-aware path scoring.
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
    /// Per-attempt reply timeout in milliseconds.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Administrative health switch.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

const fn default_cost_tier() -> u8 {
    1
}

const fn default_max_concurrency() -> u32 {
    4
}

const fn default_timeout_ms() -> u64 {
    60_000
}

const fn default_enabled() -> bool {
    true
}

/// Quality of a capability match between a peer card and a requested capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    None,
    Relay,
    Wildcard,
    Exact,
}

impl MatchKind {
    pub const fn bonus(self) -> f64 {
        match self {
            Self::None => -1000.0,
            Self::Relay => 0.0,
            Self::Wildcard => 15.0,
            Self::Exact => 30.0,
        }
    }
}

impl PeerCard {
    /// Check whether this peer satisfies label selectors and taint tolerations.
    ///
    /// Every `(k, v)` in `selectors` must match `self.labels`. Every taint in `self.taints` must
    /// appear in `tolerations` (or `tolerations` contains `"*"`).
    pub fn matches_scheduling(
        &self,
        selectors: &BTreeMap<String, String>,
        tolerations: &[String],
    ) -> bool {
        for (k, v) in selectors {
            if self
                .labels
                .get(k)
                .is_none_or(|actual| !actual.eq_ignore_ascii_case(v))
            {
                return false;
            }
        }
        if !self.taints.is_empty() {
            let allow_all = tolerations.iter().any(|t| t == "*");
            if !allow_all {
                for taint in &self.taints {
                    if !tolerations.iter().any(|t| t.eq_ignore_ascii_case(taint)) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Check how well this peer satisfies a requested capability tag (e.g. `rust.audit`).
    pub fn match_capability(&self, wanted: &str) -> MatchKind {
        let wanted = wanted.to_ascii_lowercase();
        let mut best = MatchKind::None;
        for cap in &self.capabilities {
            let cap_norm = cap.trim().to_ascii_lowercase();
            if cap_norm == wanted {
                return MatchKind::Exact;
            }
            if cap_norm == "*" {
                if best < MatchKind::Wildcard {
                    best = MatchKind::Wildcard;
                }
                continue;
            }
            if let Some(prefix) = cap_norm.strip_suffix(".*")
                && (wanted == prefix
                    || (wanted.starts_with(prefix)
                        && wanted.as_bytes().get(prefix.len()) == Some(&b'.')))
                && best < MatchKind::Wildcard
            {
                best = MatchKind::Wildcard;
            }
        }
        if best == MatchKind::None && self.is_relay {
            MatchKind::Relay
        } else {
            best
        }
    }
}
