//! Cluster capability discovery, provider-label codec, and latency-ranked node matching.
//!
//! Single source of truth shared by `anix-agent hive find`, `GET /api/hive/find`, and
//! `anix-web`'s plugin capability broadcaster.
//!
//! Provider bookkeeping rides over existing Hive `PeerAnnouncement.labels` / `RelaySelfInfo.labels`
//! using the reserved `cap.provider.<capability>` key (`"<kind>:<plugin_id>"`), so mixed-version
//! clusters propagate plugin-backed capabilities cleanly over both Direct P2P Gossip and
//! Blind-E2E Relay with zero wire-format breakage.

use std::collections::BTreeMap;

use hive_router::{Endpoint, MatchKind, PeerCard};
use serde::{Deserialize, Serialize};

use crate::mesh_http::{TopologyPeerView, TopologySnapshot};

/// Reserved Hive label prefix mapping an advertised capability to its backing local plugin.
pub const CAP_PROVIDER_LABEL_PREFIX: &str = "cap.provider.";

/// Encode a plugin provider binding into a reserved Hive node label.
pub fn encode_cap_provider_label(
    capability: &str,
    provider_kind: &str,
    plugin_id: &str,
) -> (String, String) {
    (
        format!(
            "{CAP_PROVIDER_LABEL_PREFIX}{}",
            capability.trim().to_ascii_lowercase()
        ),
        format!(
            "{}:{}",
            provider_kind.trim().to_ascii_lowercase(),
            plugin_id.trim().to_ascii_lowercase()
        ),
    )
}

/// Decode a `cap.provider.<capability>` label value into `(provider_kind, plugin_id)`.
pub fn decode_cap_provider_label(
    labels: &BTreeMap<String, String>,
    capability: &str,
) -> Option<(String, String)> {
    let key = format!(
        "{CAP_PROVIDER_LABEL_PREFIX}{}",
        capability.trim().to_ascii_lowercase()
    );
    let raw = labels.get(&key)?;
    let (kind, plugin_id) = raw.split_once(':')?;
    let kind = kind.trim().to_ascii_lowercase();
    let plugin_id = plugin_id.trim().to_ascii_lowercase();
    if kind.is_empty() || plugin_id.is_empty() {
        return None;
    }
    Some((kind, plugin_id))
}

/// Return a copy of `labels` with internal `cap.provider.*` bookkeeping entries removed.
pub fn strip_internal_labels(labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    labels
        .iter()
        .filter(|(k, _)| !k.starts_with(CAP_PROVIDER_LABEL_PREFIX))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Parse a `key=value` CLI / query label filter.
pub fn parse_label_selector(raw: &str) -> Result<(String, String), String> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(format!(
            "invalid label selector `{raw}` (expected `key=value`)"
        ));
    };
    let key = k.trim().to_ascii_lowercase();
    let val = v.trim();
    if key.is_empty() || val.is_empty() {
        return Err(format!(
            "invalid label selector `{raw}` (both key and value must be non-empty)"
        ));
    }
    Ok((key, val.to_owned()))
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex_val = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse an HTTP query string for `GET /api/hive/find` into `(query, token, refresh)`.
///
/// Supports repeatable `label=k=v&label=k2=v2`, comma-separated `label=k=v,k2=v2`,
/// repeatable `toleration=...`, `cap=...`, `exclude_self=1|true`, `limit=N`, `refresh=1|true`,
/// and `token=...`.
pub fn parse_find_query_string(
    raw: &str,
) -> Result<(CapabilityQuery, Option<String>, bool), String> {
    let mut query = CapabilityQuery::default();
    let mut token: Option<String> = None;
    let mut refresh = false;

    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (rk, rv) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode_query_component(rk);
        let val = decode_query_component(rv);
        match key.as_str() {
            "token" => {
                if !val.trim().is_empty() {
                    token = Some(val);
                }
            }
            "cap" | "capability" => {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    query.capability = Some(trimmed.to_owned());
                }
            }
            "label" | "labels" => {
                for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let (lk, lv) = parse_label_selector(item)?;
                    query.labels.insert(lk, lv);
                }
            }
            "toleration" | "tolerations" => {
                for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !query.tolerations.iter().any(|t| t == item) {
                        query.tolerations.push(item.to_owned());
                    }
                }
            }
            "exclude_self" => {
                query.exclude_self = matches!(
                    val.trim().to_ascii_lowercase().as_str(),
                    "" | "1" | "true" | "yes" | "on"
                );
            }
            "refresh" => {
                refresh = matches!(
                    val.trim().to_ascii_lowercase().as_str(),
                    "" | "1" | "true" | "yes" | "on"
                );
            }
            "limit" => {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    let n: usize = trimmed
                        .parse()
                        .map_err(|_| format!("invalid `limit` parameter `{trimmed}`"))?;
                    query.limit = Some(n);
                }
            }
            _ => {}
        }
    }
    Ok((query, token, refresh))
}

/// Filter criteria for discovering cluster nodes by capability tag, labels, and taints.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapabilityQuery {
    /// Optional capability filter: exact (e.g. `proxy.http`, `update.source`) or prefix wildcard
    /// (e.g. `proxy.*`). When omitted, matches all nodes satisfying `labels` and `tolerations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    /// Required K8s-style `key=value` node labels (case-insensitive value match).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Taint tolerations (e.g. `["prod:NoSchedule"]` or `["*"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tolerations: Vec<String>,
    /// Exclude the querying local node from candidates.
    #[serde(default)]
    pub exclude_self: bool,
    /// Optional maximum number of ranked candidates to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Single ranked cluster candidate returned by [`find_in_topology`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityMatch {
    pub node_id: String,
    pub is_local: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_capability: Option<String>,
    pub match_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_service_path: Option<String>,
    pub os: String,
    pub arch: String,
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taints: Vec<String>,
    pub endpoint: String,
    pub transport: String,
    pub ewma_latency_ms: f64,
    pub successes: u64,
    pub failures: u64,
}

fn match_capability_with_name(
    capabilities: &[String],
    wanted: &str,
) -> Option<(MatchKind, String)> {
    let wanted_norm = wanted.trim().to_ascii_lowercase();
    if wanted_norm.is_empty() {
        return None;
    }
    let wanted_prefix = wanted_norm.strip_suffix(".*");
    let mut wildcard_hit: Option<String> = None;

    for raw in capabilities {
        let cap = raw.trim().to_ascii_lowercase();
        if cap.is_empty() {
            continue;
        }
        if cap == wanted_norm {
            return Some((MatchKind::Exact, cap));
        }
        if wildcard_hit.is_none() {
            if wanted_norm == "*" || cap == "*" {
                wildcard_hit = Some(cap);
            } else if let Some(prefix) = wanted_prefix
                && (cap == prefix
                    || (cap.starts_with(prefix) && cap.as_bytes().get(prefix.len()) == Some(&b'.')))
            {
                wildcard_hit = Some(cap);
            } else if let Some(prefix) = cap.strip_suffix(".*")
                && (wanted_norm == prefix
                    || (wanted_norm.starts_with(prefix)
                        && wanted_norm.as_bytes().get(prefix.len()) == Some(&b'.')))
            {
                wildcard_hit = Some(cap);
            }
        }
    }
    wildcard_hit.map(|c| (MatchKind::Wildcard, c))
}

fn is_remote_mesh_node_peer(peer: &TopologyPeerView) -> bool {
    let ep = peer.endpoint.as_str();
    ep.starts_with("anixh://")
        || ep.starts_with("anixr://")
        || ep.starts_with("http://")
        || ep.starts_with("https://")
}

fn classify_transport(is_local: bool, endpoint: &str) -> &'static str {
    if is_local {
        "local"
    } else if endpoint.starts_with("anixh://") {
        "direct"
    } else if endpoint.starts_with("anixr://") {
        "relay"
    } else {
        "other"
    }
}

fn build_service_paths(
    is_local: bool,
    node_id: &str,
    provider_kind: Option<&str>,
    plugin_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    if provider_kind != Some("service") {
        return (None, None);
    }
    let Some(pid) = plugin_id else {
        return (None, None);
    };
    if is_local {
        (
            Some(format!("/api/plugins/{pid}/service")),
            Some(format!("/ws/plugins/{pid}/service")),
        )
    } else {
        (
            Some(format!("/api/nodes/{node_id}/plugins/{pid}/service")),
            Some(format!("/ws/nodes/{node_id}/plugins/{pid}/service")),
        )
    }
}

#[derive(Debug)]
struct ScoredMatch {
    match_rank: u8,
    unhealthy_rank: u8,
    transport_rank: u8,
    latency_ms: f64,
    item: CapabilityMatch,
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate(
    node_id: &str,
    is_local: bool,
    endpoint: &str,
    capabilities: &[String],
    raw_labels: &BTreeMap<String, String>,
    taints: &[String],
    os_fallback: &str,
    arch_fallback: &str,
    ewma_latency_ms: f64,
    successes: u64,
    failures: u64,
    query: &CapabilityQuery,
) -> Option<ScoredMatch> {
    let mut sched_labels = raw_labels.clone();
    if !os_fallback.is_empty() {
        sched_labels
            .entry("os".to_owned())
            .or_insert_with(|| os_fallback.to_owned());
    }
    if !arch_fallback.is_empty() {
        sched_labels
            .entry("arch".to_owned())
            .or_insert_with(|| arch_fallback.to_owned());
    }

    let card = PeerCard {
        id: node_id.to_owned(),
        endpoint: Endpoint::from(endpoint.to_owned()),
        capabilities: capabilities.to_vec(),
        labels: sched_labels.clone(),
        taints: taints.to_vec(),
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 16,
        timeout_ms: 60_000,
        enabled: true,
    };
    if !card.matches_scheduling(&query.labels, &query.tolerations) {
        return None;
    }

    let (match_rank, match_kind, matched_capability) = match query
        .capability
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(wanted) => {
            let (mk, cap_name) = match_capability_with_name(capabilities, wanted)?;
            let (rank, kind_str) = match mk {
                MatchKind::Exact => (0u8, "exact"),
                _ => (1u8, "wildcard"),
            };
            (rank, kind_str.to_owned(), Some(cap_name))
        }
        None => (0u8, "label_only".to_owned(), None),
    };

    let (provider_kind, plugin_id) = match matched_capability.as_deref() {
        Some(cap) => match decode_cap_provider_label(raw_labels, cap) {
            Some((kind, pid)) => (Some(kind), Some(pid)),
            None => (Some("builtin".to_owned()), None),
        },
        None => (None, None),
    };
    let (service_path, ws_service_path) = build_service_paths(
        is_local,
        node_id,
        provider_kind.as_deref(),
        plugin_id.as_deref(),
    );

    let os = sched_labels.get("os").cloned().unwrap_or_default();
    let arch = sched_labels.get("arch").cloned().unwrap_or_default();
    let clean_labels = strip_internal_labels(&sched_labels);
    let transport = classify_transport(is_local, endpoint);
    let transport_rank = match transport {
        "local" => 0,
        "direct" => 1,
        "relay" => 2,
        _ => 3,
    };
    let unhealthy_rank = if !is_local && failures > 0 && successes == 0 {
        2
    } else if !is_local && failures > successes {
        1
    } else {
        0
    };
    let latency = if is_local {
        0.0
    } else if ewma_latency_ms.is_finite() && ewma_latency_ms >= 0.0 {
        ewma_latency_ms
    } else {
        500.0
    };

    Some(ScoredMatch {
        match_rank,
        unhealthy_rank,
        transport_rank,
        latency_ms: latency,
        item: CapabilityMatch {
            node_id: node_id.to_owned(),
            is_local,
            matched_capability,
            match_kind,
            plugin_id,
            provider_kind,
            service_path,
            ws_service_path,
            os,
            arch,
            labels: clean_labels,
            taints: taints.to_vec(),
            endpoint: endpoint.to_owned(),
            transport: transport.to_owned(),
            ewma_latency_ms: latency,
            successes,
            failures,
        },
    })
}

/// Discover and rank cluster nodes matching `query` from a live [`TopologySnapshot`].
///
/// Ranking order (best first):
/// 1. Exact capability match before wildcard match.
/// 2. Healthy link reliability (peers with failures-only are ranked last).
/// 3. Local node first (unless `exclude_self`), then direct P2P (`anixh://`), then Relay (`anixr://`).
/// 4. Lower EWMA latency (`ewma_latency_ms` ascending).
/// 5. Deterministic tie-break on `node_id` ascending.
pub fn find_in_topology(topo: &TopologySnapshot, query: &CapabilityQuery) -> Vec<CapabilityMatch> {
    let mut scored = Vec::new();

    if !query.exclude_self
        && let Some(hit) = evaluate_candidate(
            &topo.node_id,
            true,
            "local",
            &topo.capabilities,
            &topo.labels,
            &topo.taints,
            &topo.os,
            &topo.arch,
            0.0,
            0,
            0,
            query,
        )
    {
        scored.push(hit);
    }

    for peer in &topo.peers {
        if !peer.enabled || peer.id == topo.node_id || !is_remote_mesh_node_peer(peer) {
            continue;
        }
        if let Some(hit) = evaluate_candidate(
            &peer.id,
            false,
            &peer.endpoint,
            &peer.capabilities,
            &peer.labels,
            &peer.taints,
            "",
            "",
            peer.ewma_latency_ms,
            peer.successes,
            peer.failures,
            query,
        ) {
            scored.push(hit);
        }
    }

    scored.sort_by(|a, b| {
        a.match_rank
            .cmp(&b.match_rank)
            .then_with(|| a.unhealthy_rank.cmp(&b.unhealthy_rank))
            .then_with(|| a.transport_rank.cmp(&b.transport_rank))
            .then_with(|| a.latency_ms.total_cmp(&b.latency_ms))
            .then_with(|| a.item.node_id.cmp(&b.item.node_id))
    });

    let iter = scored.into_iter().map(|s| s.item);
    match query.limit.filter(|&n| n > 0) {
        Some(n) => iter.take(n).collect(),
        None => iter.collect(),
    }
}

/// Format ranked capability matches as concise human-readable terminal lines.
pub fn format_matches_summary(matches: &[CapabilityMatch]) -> Vec<String> {
    matches
        .iter()
        .map(|m| {
            let lat = if m.is_local {
                "local".to_owned()
            } else {
                format!("{} · {:.0}ms", m.transport, m.ewma_latency_ms)
            };
            let cap_col = m
                .matched_capability
                .as_deref()
                .map(|c| format!(" cap={c}"))
                .unwrap_or_default();
            let prov_col = match (m.provider_kind.as_deref(), m.plugin_id.as_deref()) {
                (Some(kind), Some(pid)) => format!(" plugin={pid}({kind})"),
                (Some("builtin"), None) => " provider=builtin".to_owned(),
                _ => String::new(),
            };
            let svc_col = m
                .service_path
                .as_deref()
                .map(|p| format!(" path={p}"))
                .unwrap_or_default();
            let lbls: Vec<String> = m.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let lbl_col = if lbls.is_empty() {
                String::new()
            } else {
                format!(" [{}]", lbls.join(", "))
            };
            format!(
                "  - {:<18} ({lat}){cap_col}{prov_col}{svc_col}{lbl_col}",
                m.node_id
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_topology() -> TopologySnapshot {
        let mut local_labels = BTreeMap::new();
        local_labels.insert("net".into(), "cn".into());
        let (pk, pv) = encode_cap_provider_label("desktop.view", "service", "desktop-view");
        local_labels.insert(pk, pv);

        let mut cdn_labels = BTreeMap::new();
        cdn_labels.insert("os".into(), "linux".into());
        cdn_labels.insert("arch".into(), "x86_64".into());
        cdn_labels.insert("egress".into(), "global".into());
        let (k1, v1) = encode_cap_provider_label("proxy.http", "service", "net-proxy");
        let (k2, v2) = encode_cap_provider_label("update.source", "service", "update-source");
        cdn_labels.insert(k1, v1);
        cdn_labels.insert(k2, v2);

        let mut relay_proxy_labels = BTreeMap::new();
        relay_proxy_labels.insert("os".into(), "linux".into());
        relay_proxy_labels.insert("arch".into(), "aarch64".into());
        relay_proxy_labels.insert("egress".into(), "global".into());
        let (k3, v3) = encode_cap_provider_label("proxy.http", "service", "net-proxy");
        relay_proxy_labels.insert(k3, v3);

        let mut tainted_labels = BTreeMap::new();
        tainted_labels.insert("os".into(), "linux".into());
        tainted_labels.insert("egress".into(), "global".into());
        let (k4, v4) = encode_cap_provider_label("proxy.http", "service", "net-proxy");
        tainted_labels.insert(k4, v4);

        TopologySnapshot {
            ok: true,
            node_id: "mac-local".into(),
            advertise: "100.64.0.1:19001".into(),
            listen: Some("0.0.0.0:19001".into()),
            seeds: vec![],
            relay_url: None,
            relays: vec![],
            relay_connected: false,
            workbench_available: true,
            dlq_count: 0,
            os: "macos".into(),
            arch: "aarch64".into(),
            uptime_ms: 1000,
            inflight: 0,
            capabilities: vec!["ping.mac-local".into(), "desktop.view".into()],
            labels: local_labels,
            taints: vec![],
            peers: vec![
                // Local maildir agent peer must NEVER be treated as a separate remote node.
                TopologyPeerView {
                    id: "local-worker-1".into(),
                    endpoint: "maildir:///tmp/worker".into(),
                    scheme: "maildir".into(),
                    capabilities: vec!["proxy.http".into()],
                    labels: BTreeMap::new(),
                    taints: vec![],
                    is_relay: false,
                    dynamic: false,
                    enabled: true,
                    cost_tier: 0,
                    max_concurrency: 4,
                    inflight: 0,
                    ewma_latency_ms: 1.0,
                    successes: 10,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                },
                TopologyPeerView {
                    id: "relay-arm".into(),
                    endpoint: "anixr://relay-arm".into(),
                    scheme: "anixr".into(),
                    capabilities: vec!["proxy.http".into()],
                    labels: relay_proxy_labels,
                    taints: vec![],
                    is_relay: false,
                    dynamic: true,
                    enabled: true,
                    cost_tier: 2,
                    max_concurrency: 16,
                    inflight: 0,
                    ewma_latency_ms: 15.0,
                    successes: 5,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                },
                TopologyPeerView {
                    id: "cdn-01".into(),
                    endpoint: "anixh://100.64.0.2:19001".into(),
                    scheme: "anixh".into(),
                    capabilities: vec!["proxy.http".into(), "update.source".into()],
                    labels: cdn_labels,
                    taints: vec![],
                    is_relay: false,
                    dynamic: true,
                    enabled: true,
                    cost_tier: 1,
                    max_concurrency: 16,
                    inflight: 0,
                    ewma_latency_ms: 42.0,
                    successes: 8,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                },
                TopologyPeerView {
                    id: "prod-proxy".into(),
                    endpoint: "anixh://100.64.0.9:19001".into(),
                    scheme: "anixh".into(),
                    capabilities: vec!["proxy.http".into()],
                    labels: tainted_labels,
                    taints: vec!["prod:NoSchedule".into()],
                    is_relay: false,
                    dynamic: true,
                    enabled: true,
                    cost_tier: 1,
                    max_concurrency: 16,
                    inflight: 0,
                    ewma_latency_ms: 5.0,
                    successes: 10,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                },
            ],
            recent_events: vec![],
        }
    }

    #[test]
    fn finds_and_ranks_capability_providers_with_service_paths_and_taints() {
        let topo = sample_topology();

        // 1. Exact capability match + label filter: excludes maildir local peer & tainted node,
        //    ranks direct P2P `cdn-01` ahead of relay `relay-arm`, strips internal provider labels.
        let hits = find_in_topology(
            &topo,
            &CapabilityQuery {
                capability: Some("proxy.http".into()),
                labels: BTreeMap::from([("egress".into(), "global".into())]),
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].node_id, "cdn-01");
        assert_eq!(hits[0].transport, "direct");
        assert_eq!(hits[0].plugin_id.as_deref(), Some("net-proxy"));
        assert_eq!(hits[0].provider_kind.as_deref(), Some("service"));
        assert_eq!(
            hits[0].service_path.as_deref(),
            Some("/api/nodes/cdn-01/plugins/net-proxy/service")
        );
        assert!(!hits[0].labels.contains_key("cap.provider.proxy.http"));
        assert_eq!(hits[1].node_id, "relay-arm");
        assert_eq!(hits[1].transport, "relay");

        // 2. Wildcard query (`proxy.*`) still resolves exact matched capability & plugin service path.
        let wild = find_in_topology(
            &topo,
            &CapabilityQuery {
                capability: Some("proxy.*".into()),
                tolerations: vec!["prod:NoSchedule".into()],
                limit: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(wild.len(), 1);
        assert_eq!(wild[0].node_id, "prod-proxy");
        assert_eq!(wild[0].matched_capability.as_deref(), Some("proxy.http"));
        assert_eq!(wild[0].match_kind, "wildcard");
        assert_eq!(wild[0].plugin_id.as_deref(), Some("net-proxy"));

        // 3. Local node capability matches with local `/api/plugins/<id>/service` path & respects exclude_self.
        let local_hits = find_in_topology(
            &topo,
            &CapabilityQuery {
                capability: Some("desktop.view".into()),
                labels: BTreeMap::from([("os".into(), "macos".into())]),
                ..Default::default()
            },
        );
        assert_eq!(local_hits.len(), 1);
        assert!(local_hits[0].is_local);
        assert_eq!(
            local_hits[0].service_path.as_deref(),
            Some("/api/plugins/desktop-view/service")
        );

        let excluded = find_in_topology(
            &topo,
            &CapabilityQuery {
                capability: Some("desktop.view".into()),
                exclude_self: true,
                ..Default::default()
            },
        );
        assert!(excluded.is_empty());

        // 4. Label-only discovery (e.g. for fleet upgrades: all Linux nodes).
        let linux_nodes = find_in_topology(
            &topo,
            &CapabilityQuery {
                labels: BTreeMap::from([("os".into(), "linux".into())]),
                ..Default::default()
            },
        );
        assert_eq!(linux_nodes.len(), 2);
        assert_eq!(linux_nodes[0].node_id, "cdn-01");
        assert_eq!(linux_nodes[0].match_kind, "label_only");

        // 5. HTTP query string parser supports repeatable & comma-separated labels + flags.
        let (parsed_q, parsed_tok, parsed_ref) = parse_find_query_string(
            "cap=proxy.http&label=os%3Dlinux&label=egress=global,arch=x86_64&toleration=prod%3ANoSchedule&exclude_self=1&limit=2&refresh=true&token=abc",
        )
        .unwrap();
        assert_eq!(parsed_q.capability.as_deref(), Some("proxy.http"));
        assert_eq!(parsed_q.labels.get("os").map(String::as_str), Some("linux"));
        assert_eq!(
            parsed_q.labels.get("egress").map(String::as_str),
            Some("global")
        );
        assert_eq!(
            parsed_q.labels.get("arch").map(String::as_str),
            Some("x86_64")
        );
        assert_eq!(parsed_q.tolerations, vec!["prod:NoSchedule"]);
        assert!(parsed_q.exclude_self);
        assert_eq!(parsed_q.limit, Some(2));
        assert_eq!(parsed_tok.as_deref(), Some("abc"));
        assert!(parsed_ref);
        assert!(parse_find_query_string("label=malformed").is_err());
    }
}
