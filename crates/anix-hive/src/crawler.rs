//! Federated BFS Mesh Topology Crawler (`GET /v1/topology` with `/v1/health` fallback)
//! and upstream `/v1/events` SSE subscriber for multi-machine Hive visualization.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hive_auth::{PqClientPool, PqServerConfig, connect_pq_sync};
use serde::{Deserialize, Serialize};

use crate::mesh_http::{MeshSharedState, RouteEventRecord, TopologyPeerView, TopologySnapshot};
use crate::relay::RelayClientHandle;

const CRAWL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CRAWL_NODES: usize = 64;

#[derive(Debug, Clone, Deserialize)]
struct RemoteTopology {
    node_id: String,
    advertise: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    uptime_ms: u64,
    #[serde(default)]
    inflight: usize,
    #[serde(default)]
    relay_connected: bool,
    #[serde(default)]
    workbench_available: bool,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    taints: Vec<String>,
    #[serde(default)]
    peers: Vec<RemotePeerView>,
    #[serde(default)]
    recent_events: Vec<MeshEvent>,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteHealth {
    node_id: String,
    #[serde(default)]
    advertise: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RemotePeerView {
    id: String,
    endpoint: String,
    #[serde(default)]
    scheme: String,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    taints: Vec<String>,
    #[serde(default)]
    dynamic: bool,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    cost_tier: u8,
    #[serde(default)]
    inflight: u32,
    #[serde(default)]
    ewma_latency_ms: f64,
    #[serde(default)]
    successes: u64,
    #[serde(default)]
    failures: u64,
    #[serde(default)]
    pheromones: BTreeMap<String, f64>,
}

const fn default_true() -> bool {
    true
}

impl From<TopologyPeerView> for RemotePeerView {
    fn from(p: TopologyPeerView) -> Self {
        Self {
            id: p.id,
            endpoint: p.endpoint,
            scheme: p.scheme,
            capabilities: p.capabilities,
            labels: p.labels,
            taints: p.taints,
            dynamic: p.dynamic,
            enabled: p.enabled,
            cost_tier: p.cost_tier,
            inflight: p.inflight,
            ewma_latency_ms: p.ewma_latency_ms,
            successes: p.successes,
            failures: p.failures,
            pheromones: p.pheromones,
        }
    }
}

impl From<RouteEventRecord> for MeshEvent {
    fn from(ev: RouteEventRecord) -> Self {
        Self {
            seq: ev.seq,
            ts_ms: ev.ts_ms,
            kind: ev.kind,
            node_id: ev.node_id,
            target: ev.target,
            peer_id: ev.peer_id,
            exit_code: ev.exit_code,
            detail: ev.detail,
        }
    }
}

impl From<TopologySnapshot> for RemoteTopology {
    fn from(t: TopologySnapshot) -> Self {
        Self {
            node_id: t.node_id,
            advertise: t.advertise,
            os: t.os,
            arch: t.arch,
            uptime_ms: t.uptime_ms,
            inflight: t.inflight,
            relay_connected: t.relay_connected,
            workbench_available: t.workbench_available,
            capabilities: t.capabilities,
            labels: t.labels,
            taints: t.taints,
            peers: t.peers.into_iter().map(RemotePeerView::from).collect(),
            recent_events: t.recent_events.into_iter().map(MeshEvent::from).collect(),
        }
    }
}

/// Unified node in the global mesh graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshNode {
    pub id: String,
    /// `"gateway"` | `"channel"` | `"spawner"` | `"agent"`
    pub kind: String,
    pub online: bool,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default)]
    pub workbench_available: bool,
    #[serde(default)]
    pub relay_connected: bool,
    pub legacy_health_only: bool,
    pub host_gateway: Option<String>,
    pub advertise: Option<String>,
    pub endpoint: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub uptime_ms: Option<u64>,
    pub inflight: u32,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    pub cost_tier: Option<u8>,
    pub successes: u64,
    pub failures: u64,
    pub ewma_latency_ms: Option<f64>,
    pub pheromones: BTreeMap<String, f64>,
}

/// Directed edge between two nodes in the global mesh graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshEdge {
    pub from: String,
    pub to: String,
    /// `"mesh"` (cross-machine `anixh://` / `anixr://`) or `"local"` (`maildir://` / plugin)
    pub kind: String,
    pub scheme: String,
    #[serde(default)]
    pub is_relay: bool,
    pub dynamic: bool,
    pub enabled: bool,
    pub inflight: u32,
    pub ewma_latency_ms: f64,
    pub successes: u64,
    pub failures: u64,
    pub pheromone_avg: f64,
}

/// Recent routing event collected from any crawled gateway.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshEvent {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub ts_ms: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub peer_id: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub detail: String,
}

/// Complete federated mesh snapshot served by `GET /api/hive/mesh` and `GET /api/hive/stream`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalMeshView {
    pub ok: bool,
    pub entry: String,
    pub local_node_id: Option<String>,
    pub crawled_at_ms: u64,
    pub gateways_crawled: usize,
    pub errors: Vec<String>,
    pub nodes: Vec<MeshNode>,
    pub edges: Vec<MeshEdge>,
    pub events: Vec<MeshEvent>,
}

/// Extract canonical `host:port` from `anixh://host:port`, `http://host:port`, or bare `host:port`.
pub fn normalize_host_port(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("anixh://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host_port = stripped.split('/').next().unwrap_or("").trim();
    if host_port.is_empty() || !host_port.contains(':') {
        return Err(format!(
            "invalid gateway address `{raw}` (expected host:port)"
        ));
    }
    Ok(host_port.to_string())
}

fn is_relay_peer_endpoint(scheme: &str, endpoint: &str) -> bool {
    scheme.eq_ignore_ascii_case("anixr") || endpoint.starts_with("anixr://")
}

fn is_mesh_peer_endpoint(scheme: &str, endpoint: &str) -> bool {
    scheme.eq_ignore_ascii_case("anixh")
        || endpoint.starts_with("anixh://")
        || is_relay_peer_endpoint(scheme, endpoint)
}

fn strip_mesh_scheme(endpoint: &str) -> &str {
    endpoint.strip_prefix("anixh://").unwrap_or(endpoint)
}

/// Returns `true` when a Hive peer is a lightweight / IoT / capability-only node
/// (e.g. ESP32-S3 running `anix-esp32-hive`, MCU, WASM, or microservice) that does NOT
/// host a desktop `workbench-host` HTTP/WS daemon.
pub fn is_light_iot_peer(
    peer_id: &str,
    capabilities: &[String],
    labels: &BTreeMap<String, String>,
) -> bool {
    if capabilities
        .iter()
        .any(|c| c == "spawn.agent" || c.starts_with("spawn.") || c.starts_with("exec."))
    {
        return false;
    }
    if let Some(os) = labels.get("os")
        && matches!(
            os.to_ascii_lowercase().as_str(),
            "espidf" | "freertos" | "zephyr" | "embassy" | "wasm" | "mcu" | "iot" | "rtos"
        )
    {
        return true;
    }
    if let Some(rt) = labels.get("runtime") {
        let low = rt.to_ascii_lowercase();
        if low.contains("esp32")
            || low.contains("iot")
            || low.contains("mcu")
            || low.contains("light")
        {
            return true;
        }
    }
    for key in ["node_kind", "kind"] {
        if let Some(k) = labels.get(key)
            && matches!(
                k.to_ascii_lowercase().as_str(),
                "iot" | "light" | "edge" | "device"
            )
        {
            return true;
        }
    }
    let desc_cap = format!("describe.{peer_id}");
    let tool_cap = format!("tool.{peer_id}");
    capabilities
        .iter()
        .any(|c| c == &desc_cap || c == &tool_cap)
}

/// Returns `true` when a peer is an IoT / MCU / mobile edge device (e.g. ESP32-S3 or Android
/// `anix-android`) that does NOT expose desktop `/_hive/topology`, `/api/fleet/*`,
/// `/api/config/cluster/*`, or coding-agent `/api/sessions/delegate` endpoints.
///
/// Unlike [`is_light_iot_peer`], Android device nodes return `true` here even when they advertise
/// `spawn.<node_id>` and `workbench_available=true` for WebUI chat/device-tools.
pub fn is_edge_device_peer(
    peer_id: &str,
    capabilities: &[String],
    labels: &BTreeMap<String, String>,
) -> bool {
    if is_light_iot_peer(peer_id, capabilities, labels) {
        return true;
    }
    if capabilities
        .iter()
        .any(|c| c == "spawn.agent" || c.starts_with("exec."))
    {
        return false;
    }
    if let Some(os) = labels.get("os")
        && os.eq_ignore_ascii_case("android")
    {
        return true;
    }
    if let Some(rt) = labels.get("runtime")
        && rt.to_ascii_lowercase().contains("android")
    {
        return true;
    }
    for key in ["node_kind", "kind"] {
        if let Some(k) = labels.get(key)
            && matches!(
                k.to_ascii_lowercase().as_str(),
                "iot" | "light" | "edge" | "device"
            )
        {
            return true;
        }
    }
    false
}

fn is_measured_peer_latency(ewma_latency_ms: f64, successes: u64) -> bool {
    ewma_latency_ms > 0.0 && (successes > 0 || (ewma_latency_ms - 500.0).abs() > 0.5)
}

#[allow(clippy::too_many_arguments)]
fn ingest_topology(
    topo: RemoteTopology,
    local_node_id: Option<&str>,
    measured_rtt_ms: Option<f64>,
    nodes: &mut BTreeMap<String, MeshNode>,
    edges: &mut BTreeMap<(String, String), MeshEdge>,
    events: &mut Vec<MeshEvent>,
    visited_addrs: &mut BTreeSet<String>,
    queue: &mut VecDeque<String>,
) {
    let gw_id = topo.node_id.clone();
    let is_local = local_node_id == Some(gw_id.as_str());
    visited_addrs.insert(format!("anixr://{gw_id}"));
    if let Ok(adv_norm) = normalize_host_port(&topo.advertise) {
        visited_addrs.insert(adv_norm);
    }

    let adv_clean = strip_mesh_scheme(&topo.advertise).to_string();
    let existing_stats = nodes.get(&gw_id).cloned();
    let resolved_latency = measured_rtt_ms
        .filter(|v| *v > 0.0)
        .or_else(|| existing_stats.as_ref().and_then(|n| n.ewma_latency_ms));

    if let (Some(rtt), Some(loc)) = (measured_rtt_ms.filter(|v| *v > 0.0), local_node_id)
        && loc != gw_id
        && let Some(edge) = edges.get_mut(&(loc.to_owned(), gw_id.clone()))
        && !is_measured_peer_latency(edge.ewma_latency_ms, edge.successes)
    {
        edge.ewma_latency_ms = rtt;
    }

    nodes.insert(
        gw_id.clone(),
        MeshNode {
            id: gw_id.clone(),
            kind: "gateway".into(),
            online: true,
            is_local,
            workbench_available: topo.workbench_available || is_local,
            relay_connected: topo.relay_connected,
            legacy_health_only: false,
            host_gateway: None,
            advertise: if adv_clean.is_empty() {
                None
            } else {
                Some(adv_clean.clone())
            },
            endpoint: if adv_clean.is_empty() {
                None
            } else {
                Some(format!("anixh://{adv_clean}"))
            },
            os: (!topo.os.is_empty()).then_some(topo.os.clone()),
            arch: (!topo.arch.is_empty()).then_some(topo.arch.clone()),
            uptime_ms: Some(topo.uptime_ms),
            inflight: topo.inflight as u32,
            capabilities: topo.capabilities.clone(),
            labels: topo.labels.clone(),
            taints: topo.taints.clone(),
            cost_tier: existing_stats.as_ref().and_then(|n| n.cost_tier),
            successes: existing_stats.as_ref().map_or(0, |n| n.successes),
            failures: existing_stats.as_ref().map_or(0, |n| n.failures),
            ewma_latency_ms: resolved_latency,
            pheromones: existing_stats.map(|n| n.pheromones).unwrap_or_default(),
        },
    );

    for peer in topo.peers {
        let is_relay_ep = is_relay_peer_endpoint(&peer.scheme, &peer.endpoint);
        let is_mesh_peer = is_mesh_peer_endpoint(&peer.scheme, &peer.endpoint);
        let ph_avg = if peer.pheromones.is_empty() {
            0.50
        } else {
            peer.pheromones.values().sum::<f64>() / (peer.pheromones.len() as f64)
        };

        edges.insert(
            (gw_id.clone(), peer.id.clone()),
            MeshEdge {
                from: gw_id.clone(),
                to: peer.id.clone(),
                kind: if is_mesh_peer {
                    "mesh".into()
                } else {
                    "local".into()
                },
                scheme: if peer.scheme.is_empty() {
                    if is_relay_ep {
                        "relay".into()
                    } else if is_mesh_peer {
                        "anixh".into()
                    } else {
                        "maildir".into()
                    }
                } else if peer.scheme.eq_ignore_ascii_case("hive") {
                    "anixh".into()
                } else {
                    peer.scheme.clone()
                },
                is_relay: is_relay_ep,
                dynamic: peer.dynamic,
                enabled: peer.enabled,
                inflight: peer.inflight,
                ewma_latency_ms: if is_measured_peer_latency(peer.ewma_latency_ms, peer.successes) {
                    peer.ewma_latency_ms
                } else {
                    0.0
                },
                successes: peer.successes,
                failures: peer.failures,
                pheromone_avg: ph_avg,
            },
        );

        if is_mesh_peer {
            let is_light = is_light_iot_peer(&peer.id, &peer.capabilities, &peer.labels);
            let skip_crawl = is_edge_device_peer(&peer.id, &peer.capabilities, &peer.labels);
            if !skip_crawl {
                if is_relay_ep {
                    let relay_key = format!("anixr://{}", peer.id);
                    if local_node_id != Some(peer.id.as_str())
                        && visited_addrs.insert(relay_key.clone())
                    {
                        queue.push_back(relay_key);
                    }
                } else if let Ok(next_addr) = normalize_host_port(&peer.endpoint)
                    && visited_addrs.insert(next_addr.clone())
                {
                    queue.push_back(next_addr);
                }
            }
            // Merge link metrics onto an already-discovered gateway or insert a placeholder.
            let peer_measured_lat = is_measured_peer_latency(peer.ewma_latency_ms, peer.successes)
                .then_some(peer.ewma_latency_ms);
            let label_wb = peer
                .labels
                .get("workbench_available")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            if let Some(existing) = nodes.get_mut(&peer.id) {
                if existing.ewma_latency_ms.is_none()
                    && let Some(lat) = peer_measured_lat
                {
                    existing.ewma_latency_ms = Some(lat);
                }
                existing.successes = existing.successes.max(peer.successes);
                existing.failures = existing.failures.max(peer.failures);
                if existing.pheromones.is_empty() && !peer.pheromones.is_empty() {
                    existing.pheromones = peer.pheromones.clone();
                }
                if is_light {
                    existing.workbench_available = false;
                }
            } else {
                let adv = (!is_relay_ep).then(|| strip_mesh_scheme(&peer.endpoint).to_string());
                nodes.insert(
                    peer.id.clone(),
                    MeshNode {
                        id: peer.id.clone(),
                        kind: "gateway".into(),
                        online: if is_relay_ep || skip_crawl {
                            peer.enabled
                        } else {
                            false
                        },
                        is_local: local_node_id == Some(peer.id.as_str()),
                        workbench_available: !is_light && peer.enabled && (is_relay_ep || label_wb),
                        relay_connected: is_relay_ep,
                        legacy_health_only: false,
                        host_gateway: None,
                        advertise: adv.clone(),
                        endpoint: if is_relay_ep {
                            Some(peer.endpoint.clone())
                        } else {
                            adv.map(|a| format!("anixh://{a}"))
                        },
                        os: peer.labels.get("os").cloned(),
                        arch: peer.labels.get("arch").cloned(),
                        uptime_ms: None,
                        inflight: peer.inflight,
                        capabilities: peer.capabilities.clone(),
                        labels: peer.labels.clone(),
                        taints: peer.taints.clone(),
                        cost_tier: Some(peer.cost_tier),
                        successes: peer.successes,
                        failures: peer.failures,
                        ewma_latency_ms: peer_measured_lat,
                        pheromones: peer.pheromones.clone(),
                    },
                );
            }
        } else if !nodes
            .get(&peer.id)
            .is_some_and(|existing| existing.kind == "gateway")
        {
            let kind = classify_local_peer(&peer.id, &peer.capabilities);
            let peer_measured_lat = is_measured_peer_latency(peer.ewma_latency_ms, peer.successes)
                .then_some(peer.ewma_latency_ms);
            nodes.insert(
                peer.id.clone(),
                MeshNode {
                    id: peer.id.clone(),
                    kind: kind.into(),
                    online: peer.enabled,
                    is_local: false,
                    workbench_available: false,
                    relay_connected: false,
                    legacy_health_only: false,
                    host_gateway: Some(gw_id.clone()),
                    advertise: None,
                    endpoint: Some(peer.endpoint.clone()),
                    os: peer.labels.get("os").cloned(),
                    arch: peer.labels.get("arch").cloned(),
                    uptime_ms: None,
                    inflight: peer.inflight,
                    capabilities: peer.capabilities.clone(),
                    labels: peer.labels.clone(),
                    taints: peer.taints.clone(),
                    cost_tier: Some(peer.cost_tier),
                    successes: peer.successes,
                    failures: peer.failures,
                    ewma_latency_ms: peer_measured_lat,
                    pheromones: peer.pheromones.clone(),
                },
            );
        }
    }

    events.extend(topo.recent_events);
}

/// Crawl the entire reachable Anix Hive mesh starting directly from the in-process
/// [`MeshSharedState`] (zero extra HTTP hop for self) and fanning out via BFS to remote peers.
///
/// If `entry_override` is `Some` and points to a different gateway address, crawls from that
/// entry gateway instead.
pub fn crawl_mesh_from_shared(
    shared: &MeshSharedState,
    entry_override: Option<&str>,
) -> GlobalMeshView {
    let token = shared.token();
    let local_topo = shared.topology_snapshot();
    let local_id = local_topo.node_id.clone();
    let local_adv = strip_mesh_scheme(&local_topo.advertise).to_string();

    if let Some(custom) = entry_override.map(str::trim).filter(|s| !s.is_empty()) {
        let same_as_local = custom.eq_ignore_ascii_case(&local_id)
            || normalize_host_port(custom)
                .ok()
                .zip(normalize_host_port(&local_adv).ok())
                .is_some_and(|(a, b)| a == b);
        if !same_as_local {
            let mut view = crawl_mesh(custom, token.as_deref());
            view.local_node_id = Some(local_id.clone());
            for n in &mut view.nodes {
                if n.id == local_id {
                    n.is_local = true;
                    n.workbench_available = true;
                }
            }
            return view;
        }
    }

    let crawled_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let mut errors = Vec::new();
    let mut nodes: BTreeMap<String, MeshNode> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String), MeshEdge> = BTreeMap::new();
    let mut events: Vec<MeshEvent> = Vec::new();
    let mut visited_addrs: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    if let Ok(norm) = normalize_host_port(&local_adv) {
        visited_addrs.insert(norm);
    }

    ingest_topology(
        RemoteTopology::from(local_topo),
        Some(&local_id),
        None,
        &mut nodes,
        &mut edges,
        &mut events,
        &mut visited_addrs,
        &mut queue,
    );

    let pq_cfg = shared.pq_config();
    let pq_pool = shared.pq_pool();
    let relay_client = shared.relay_client();
    let mut gateways_crawled = 1usize;
    crawl_queue(
        &mut queue,
        &mut visited_addrs,
        &mut gateways_crawled,
        Some(&local_id),
        token.as_deref(),
        pq_cfg.as_deref(),
        Some(pq_pool.as_ref()),
        relay_client.as_ref(),
        &mut nodes,
        &mut edges,
        &mut events,
        &mut errors,
    );

    finalize_view(
        if local_adv.is_empty() {
            local_id.clone()
        } else {
            format!("anixh://{local_adv}")
        },
        Some(local_id),
        crawled_at_ms,
        gateways_crawled,
        errors,
        nodes,
        edges,
        events,
    )
}

/// Crawl the entire reachable Anix Hive mesh starting from ANY single gateway node URI/host:port.
pub fn crawl_mesh(entry: &str, token: Option<&str>) -> GlobalMeshView {
    let crawled_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let mut errors = Vec::new();
    let mut nodes: BTreeMap<String, MeshNode> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String), MeshEdge> = BTreeMap::new();
    let mut events: Vec<MeshEvent> = Vec::new();
    let mut visited_addrs: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    match normalize_host_port(entry) {
        Ok(addr) => {
            visited_addrs.insert(addr.clone());
            queue.push_back(addr);
        }
        Err(err) => {
            return GlobalMeshView {
                ok: false,
                entry: entry.to_string(),
                local_node_id: None,
                crawled_at_ms,
                gateways_crawled: 0,
                errors: vec![err],
                nodes: Vec::new(),
                edges: Vec::new(),
                events: Vec::new(),
            };
        }
    }

    let mut gateways_crawled = 0usize;
    crawl_queue(
        &mut queue,
        &mut visited_addrs,
        &mut gateways_crawled,
        None,
        token,
        None,
        None,
        None,
        &mut nodes,
        &mut edges,
        &mut events,
        &mut errors,
    );

    finalize_view(
        entry.to_string(),
        None,
        crawled_at_ms,
        gateways_crawled,
        errors,
        nodes,
        edges,
        events,
    )
}

#[allow(clippy::too_many_arguments)]
fn crawl_queue(
    queue: &mut VecDeque<String>,
    visited_addrs: &mut BTreeSet<String>,
    gateways_crawled: &mut usize,
    local_node_id: Option<&str>,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    relay_client: Option<&RelayClientHandle>,
    nodes: &mut BTreeMap<String, MeshNode>,
    edges: &mut BTreeMap<(String, String), MeshEdge>,
    events: &mut Vec<MeshEvent>,
    errors: &mut Vec<String>,
) {
    while let Some(host_port) = queue.pop_front() {
        if *gateways_crawled >= MAX_CRAWL_NODES {
            break;
        }
        if let Some(peer_id) = host_port.strip_prefix("anixr://") {
            if nodes.get(peer_id).is_some_and(|n| n.uptime_ms.is_some()) {
                continue;
            }
            let Some(relay) = relay_client else {
                continue;
            };
            if !relay.has_peer(peer_id) {
                continue;
            }
            let probe_started = std::time::Instant::now();
            match relay
                .fetch_topology_blocking(peer_id, Duration::from_secs(3))
                .and_then(|body| {
                    serde_json::from_slice::<RemoteTopology>(&body)
                        .map_err(|e| format!("invalid relay topology JSON from `{peer_id}`: {e}"))
                }) {
                Ok(topo) => {
                    let rtt_ms = (probe_started.elapsed().as_secs_f64() * 1000.0).max(0.5);
                    *gateways_crawled += 1;
                    ingest_topology(
                        topo,
                        local_node_id,
                        Some(rtt_ms),
                        nodes,
                        edges,
                        events,
                        visited_addrs,
                        queue,
                    );
                }
                Err(err) => {
                    if let Some(n) = nodes.get_mut(peer_id)
                        && !n
                            .capabilities
                            .iter()
                            .any(|c| c == "spawn.agent" || c.starts_with("spawn."))
                    {
                        n.workbench_available = false;
                    }
                    errors.push(format!("anixr://{peer_id}: {err}"));
                }
            }
            continue;
        }
        let probe_started = std::time::Instant::now();
        match fetch_node_topology(&host_port, token, pq_cfg, pq_pool) {
            Ok(NodeFetch::Full(topo)) => {
                let rtt_ms = (probe_started.elapsed().as_secs_f64() * 1000.0).max(0.5);
                *gateways_crawled += 1;
                ingest_topology(
                    topo,
                    local_node_id,
                    Some(rtt_ms),
                    nodes,
                    edges,
                    events,
                    visited_addrs,
                    queue,
                );
            }
            Ok(NodeFetch::HealthOnly(h)) => {
                let rtt_ms = (probe_started.elapsed().as_secs_f64() * 1000.0).max(0.5);
                *gateways_crawled += 1;
                let gw_id = h.node_id.clone();
                let adv = if h.advertise.is_empty() {
                    host_port.clone()
                } else {
                    strip_mesh_scheme(&h.advertise).to_string()
                };
                nodes.insert(
                    gw_id.clone(),
                    MeshNode {
                        id: gw_id.clone(),
                        kind: "gateway".into(),
                        online: true,
                        is_local: local_node_id == Some(gw_id.as_str()),
                        workbench_available: false,
                        relay_connected: false,
                        legacy_health_only: true,
                        host_gateway: None,
                        advertise: Some(adv.clone()),
                        endpoint: Some(format!("anixh://{adv}")),
                        os: (!h.os.is_empty()).then_some(h.os),
                        arch: (!h.arch.is_empty()).then_some(h.arch),
                        uptime_ms: None,
                        inflight: 0,
                        capabilities: h.capabilities,
                        labels: BTreeMap::new(),
                        taints: Vec::new(),
                        cost_tier: None,
                        successes: 0,
                        failures: 0,
                        ewma_latency_ms: Some(rtt_ms),
                        pheromones: BTreeMap::new(),
                    },
                );
            }
            Err(err) => {
                errors.push(format!("{host_port}: {err}"));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_view(
    entry: String,
    local_node_id: Option<String>,
    crawled_at_ms: u64,
    gateways_crawled: usize,
    errors: Vec<String>,
    nodes: BTreeMap<String, MeshNode>,
    edges: BTreeMap<(String, String), MeshEdge>,
    mut events: Vec<MeshEvent>,
) -> GlobalMeshView {
    events.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then_with(|| b.seq.cmp(&a.seq)));
    events.truncate(80);
    GlobalMeshView {
        ok: gateways_crawled > 0,
        entry,
        local_node_id,
        crawled_at_ms,
        gateways_crawled,
        errors,
        nodes: nodes.into_values().collect(),
        edges: edges.into_values().collect(),
        events,
    }
}

/// Resolve a remote gateway `node_id` to its `host:port` HTTP address using direct local peers
/// first, falling back to a federated crawl if the node is reachable multi-hop.
pub fn resolve_node_http_addr(shared: &MeshSharedState, node_id: &str) -> Option<String> {
    let topo = shared.topology_snapshot();
    for p in &topo.peers {
        if p.id.eq_ignore_ascii_case(node_id)
            && is_mesh_peer_endpoint(&p.scheme, &p.endpoint)
            && let Ok(addr) = normalize_host_port(&p.endpoint)
        {
            return Some(addr);
        }
    }
    let view = crawl_mesh_from_shared(shared, None);
    view.nodes.into_iter().find_map(|n| {
        if n.kind == "gateway" && n.id.eq_ignore_ascii_case(node_id) {
            n.advertise
                .as_deref()
                .or(n.endpoint.as_deref())
                .and_then(|ep| normalize_host_port(ep).ok())
        } else {
            None
        }
    })
}

pub fn classify_local_peer(id: &str, caps: &[String]) -> &'static str {
    let lower_id = id.to_ascii_lowercase();
    if lower_id.starts_with("spawner-")
        || caps
            .iter()
            .any(|c| c.to_ascii_lowercase().starts_with("spawn."))
    {
        "spawner"
    } else if lower_id.contains("channel")
        || lower_id.contains("feishu")
        || lower_id.contains("telegram")
        || caps.iter().any(|c| {
            let l = c.to_ascii_lowercase();
            l.starts_with("notify.") || l.starts_with("im.")
        })
    {
        "channel"
    } else {
        "agent"
    }
}

enum NodeFetch {
    Full(RemoteTopology),
    HealthOnly(RemoteHealth),
}

fn fetch_node_topology(
    host_port: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
) -> Result<NodeFetch, String> {
    match http_get_pq(host_port, "/v1/topology", token, pq_cfg, pq_pool) {
        Ok((200, body)) => {
            let topo: RemoteTopology =
                serde_json::from_slice(&body).map_err(|e| format!("bad /v1/topology JSON: {e}"))?;
            Ok(NodeFetch::Full(topo))
        }
        Ok((404, _)) => {
            let (status, body) = http_get(host_port, "/v1/health", None)?;
            if status != 200 {
                return Err(format!("/v1/health returned HTTP {status}"));
            }
            let h: RemoteHealth =
                serde_json::from_slice(&body).map_err(|e| format!("bad /v1/health JSON: {e}"))?;
            Ok(NodeFetch::HealthOnly(h))
        }
        Ok((status, body)) => Err(format!(
            "/v1/topology returned HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        )),
        Err(err) => Err(err),
    }
}

fn http_get_pq(
    host_port: &str,
    path: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
) -> Result<(u16, Vec<u8>), String> {
    if let Some(cfg) = pq_cfg {
        if let Some(pool) = pq_pool {
            return pool.request_json(host_port, "GET", path, &[], cfg, CRAWL_TIMEOUT);
        }
        let one_shot = PqClientPool::new();
        return one_shot.request_json(host_port, "GET", path, &[], cfg, CRAWL_TIMEOUT);
    }
    http_get(host_port, path, token)
}

fn http_get(host_port: &str, path: &str, token: Option<&str>) -> Result<(u16, Vec<u8>), String> {
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("resolve failed: {e}"))?
        .next()
        .ok_or_else(|| "no resolved address".to_string())?;
    let mut stream =
        TcpStream::connect_timeout(&addr, CRAWL_TIMEOUT).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(CRAWL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CRAWL_TIMEOUT));

    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("X-Hive-Token: {tok}\r\n"));
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read: {e}"))?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "missing HTTP status".to_string())?;
    Ok((status, raw[split + 4..].to_vec()))
}

/// Subscribe to an upstream gateway's `GET /v1/events` SSE stream and invoke `on_push`
/// whenever a `data:` event arrives (zero client polling).
pub fn subscribe_upstream_sse(
    entry: &str,
    token: Option<&str>,
    on_push: impl FnMut() -> bool,
) -> Result<(), String> {
    subscribe_upstream_sse_pq(entry, token, None, on_push)
}

/// Subscribe to an upstream gateway's `GET /v1/events` SSE stream over `APQT/1` when `pq_cfg` is provided.
pub fn subscribe_upstream_sse_pq(
    entry: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    on_push: impl FnMut() -> bool,
) -> Result<(), String> {
    let host_port = normalize_host_port(entry)?;
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("resolve failed: {e}"))?
        .next()
        .ok_or_else(|| "no resolved address".to_string())?;
    let stream =
        TcpStream::connect_timeout(&addr, CRAWL_TIMEOUT).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(CRAWL_TIMEOUT));

    if let Some(cfg) = pq_cfg {
        let pq_stream = connect_pq_sync(stream, cfg)
            .map_err(|e| format!("APQT/1 handshake for SSE failed: {e}"))?;
        run_sse_stream(pq_stream, &host_port, None, on_push)
    } else {
        run_sse_stream(stream, &host_port, token, on_push)
    }
}

fn run_sse_stream<S: Read + Write>(
    mut stream: S,
    host_port: &str,
    token: Option<&str>,
    mut on_push: impl FnMut() -> bool,
) -> Result<(), String> {
    let mut req = format!(
        "GET /v1/events HTTP/1.1\r\nHost: {host_port}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("X-Hive-Token: {tok}\r\n"));
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("read status: {e}"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("upstream /v1/events returned HTTP {status}"));
    }

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return Err("upstream closed during headers".into()),
            Ok(_) => {
                if line.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
        }
    }

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.starts_with("data:") && !on_push() {
                    return Ok(());
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(err) => return Err(format!("sse read error: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_anixh_http_and_bare_addresses() {
        assert_eq!(
            normalize_host_port("anixh://100.64.0.1:19001").unwrap(),
            "100.64.0.1:19001"
        );
        assert_eq!(
            normalize_host_port("anixh://100.64.0.1:19001/v1/topology").unwrap(),
            "100.64.0.1:19001"
        );
        assert_eq!(
            normalize_host_port("http://127.0.0.1:19001").unwrap(),
            "127.0.0.1:19001"
        );
        assert_eq!(
            normalize_host_port("10.0.0.5:19001").unwrap(),
            "10.0.0.5:19001"
        );
        assert!(normalize_host_port("missing-port").is_err());
    }

    #[test]
    fn classifies_local_peers_by_id_and_capabilities() {
        assert_eq!(
            classify_local_peer("spawner-mac", &["spawn.agent".into()]),
            "spawner"
        );
        assert_eq!(
            classify_local_peer("channel-feishu", &["notify.human".into()]),
            "channel"
        );
        assert_eq!(
            classify_local_peer("review-bot", &["code.review".into()]),
            "agent"
        );
    }

    #[test]
    fn relay_peer_report_never_overwrites_local_gateway_node() {
        let mut nodes = BTreeMap::new();
        let mut edges = BTreeMap::new();
        let mut events = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();

        // 1. Ingest local Mac gateway first.
        ingest_topology(
            RemoteTopology {
                node_id: "luthicszhao-mb3".into(),
                advertise: "100.64.0.1:19001".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                uptime_ms: 1000,
                inflight: 0,
                workbench_available: true,
                relay_connected: true,
                capabilities: vec!["spawn.agent".into(), "exec.luthicszhao-mb3".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                peers: vec![RemotePeerView {
                    id: "vm-0-2-centos".into(),
                    endpoint: "anixh://49.234.221.216:39778".into(),
                    scheme: "anixh".into(),
                    capabilities: vec!["spawn.agent".into()],
                    labels: BTreeMap::new(),
                    taints: Vec::new(),
                    dynamic: true,
                    enabled: true,
                    cost_tier: 1,
                    inflight: 0,
                    ewma_latency_ms: 35.0,
                    successes: 1,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                }],
                recent_events: Vec::new(),
            },
            Some("luthicszhao-mb3"),
            None,
            &mut nodes,
            &mut edges,
            &mut events,
            &mut visited,
            &mut queue,
        );

        // 2. Remote VPS reports the Mac back as `anixr://luthicszhao-mb3`.
        ingest_topology(
            RemoteTopology {
                node_id: "vm-0-2-centos".into(),
                advertise: "49.234.221.216:39778".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                uptime_ms: 500,
                inflight: 0,
                workbench_available: true,
                relay_connected: true,
                capabilities: vec!["spawn.agent".into(), "exec.vm-0-2-centos".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                peers: vec![RemotePeerView {
                    id: "luthicszhao-mb3".into(),
                    endpoint: "anixr://luthicszhao-mb3".into(),
                    scheme: "anixr".into(),
                    capabilities: vec!["spawn.agent".into()],
                    labels: BTreeMap::new(),
                    taints: Vec::new(),
                    dynamic: true,
                    enabled: true,
                    cost_tier: 2,
                    inflight: 0,
                    ewma_latency_ms: 30.0,
                    successes: 1,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                }],
                recent_events: Vec::new(),
            },
            Some("luthicszhao-mb3"),
            None,
            &mut nodes,
            &mut edges,
            &mut events,
            &mut visited,
            &mut queue,
        );

        let mac = nodes.get("luthicszhao-mb3").expect("mac node present");
        assert_eq!(mac.kind, "gateway");
        assert!(mac.is_local);
        assert!(mac.online);
        assert!(mac.workbench_available);
        assert!(mac.host_gateway.is_none());

        let rev_edge = edges
            .get(&("vm-0-2-centos".to_owned(), "luthicszhao-mb3".to_owned()))
            .expect("reverse relay edge present");
        assert_eq!(rev_edge.kind, "mesh");
        assert_eq!(rev_edge.scheme, "anixr");
        assert!(rev_edge.is_relay);
    }

    #[test]
    fn light_iot_relay_peer_is_online_without_workbench_and_not_crawled() {
        let mut nodes = BTreeMap::new();
        let mut edges = BTreeMap::new();
        let mut events = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();

        let mut esp_labels = BTreeMap::new();
        esp_labels.insert("os".into(), "espidf".into());
        esp_labels.insert("arch".into(), "xtensa".into());
        esp_labels.insert("chip".into(), "esp32s3-n16r8".into());
        esp_labels.insert("runtime".into(), "anix-esp32-hive".into());

        ingest_topology(
            RemoteTopology {
                node_id: "luthicszhao-mb3".into(),
                advertise: "100.64.0.1:19001".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                uptime_ms: 1000,
                inflight: 0,
                workbench_available: true,
                relay_connected: true,
                capabilities: vec!["spawn.agent".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                peers: vec![RemotePeerView {
                    id: "esp32-s3".into(),
                    endpoint: "anixr://esp32-s3".into(),
                    scheme: "anixr".into(),
                    capabilities: vec![
                        "esp32s3".into(),
                        "rgb_led".into(),
                        "gpio".into(),
                        "device_info".into(),
                        "ping.esp32-s3".into(),
                    ],
                    labels: esp_labels,
                    taints: Vec::new(),
                    dynamic: true,
                    enabled: true,
                    cost_tier: 2,
                    inflight: 0,
                    ewma_latency_ms: 115.0,
                    successes: 4,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                }],
                recent_events: Vec::new(),
            },
            Some("luthicszhao-mb3"),
            None,
            &mut nodes,
            &mut edges,
            &mut events,
            &mut visited,
            &mut queue,
        );

        let esp = nodes.get("esp32-s3").expect("esp32-s3 node present");
        assert!(esp.online);
        assert!(!esp.workbench_available);
        assert_eq!(esp.os.as_deref(), Some("espidf"));
        assert_eq!(esp.arch.as_deref(), Some("xtensa"));
        assert!(
            !queue.iter().any(|q| q == "anixr://esp32-s3"),
            "light IoT node should not be queued for HTTP /v1/topology crawl"
        );
    }

    #[test]
    fn android_and_direct_iot_peers_are_never_queued_for_topology_crawl() {
        let mut nodes = BTreeMap::new();
        let mut edges = BTreeMap::new();
        let mut events = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();

        let mut android_labels = BTreeMap::new();
        android_labels.insert("os".into(), "android".into());
        android_labels.insert("arch".into(), "aarch64".into());
        android_labels.insert("node_kind".into(), "device".into());
        android_labels.insert("runtime".into(), "anix-android".into());
        android_labels.insert("workbench_available".into(), "true".into());

        let mut direct_iot_labels = BTreeMap::new();
        direct_iot_labels.insert("os".into(), "espidf".into());
        direct_iot_labels.insert("node_kind".into(), "iot".into());

        ingest_topology(
            RemoteTopology {
                node_id: "luthicszhao-mb3".into(),
                advertise: "100.64.0.1:19001".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                uptime_ms: 1000,
                inflight: 0,
                workbench_available: true,
                relay_connected: true,
                capabilities: vec!["spawn.agent".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                peers: vec![
                    RemotePeerView {
                        id: "pixel-9".into(),
                        endpoint: "anixr://pixel-9".into(),
                        scheme: "anixr".into(),
                        capabilities: vec![
                            "android".into(),
                            "device_info".into(),
                            "spawn.pixel-9".into(),
                            "describe.pixel-9".into(),
                            "tool.pixel-9".into(),
                        ],
                        labels: android_labels,
                        taints: Vec::new(),
                        dynamic: true,
                        enabled: true,
                        cost_tier: 2,
                        inflight: 0,
                        ewma_latency_ms: 42.0,
                        successes: 2,
                        failures: 0,
                        pheromones: BTreeMap::new(),
                    },
                    RemotePeerView {
                        id: "esp-lan".into(),
                        endpoint: "anixh://192.168.1.50:19001".into(),
                        scheme: "anixh".into(),
                        capabilities: vec!["describe.esp-lan".into(), "tool.esp-lan".into()],
                        labels: direct_iot_labels,
                        taints: Vec::new(),
                        dynamic: true,
                        enabled: true,
                        cost_tier: 2,
                        inflight: 0,
                        ewma_latency_ms: 12.0,
                        successes: 1,
                        failures: 0,
                        pheromones: BTreeMap::new(),
                    },
                ],
                recent_events: Vec::new(),
            },
            Some("luthicszhao-mb3"),
            None,
            &mut nodes,
            &mut edges,
            &mut events,
            &mut visited,
            &mut queue,
        );

        assert!(
            queue.is_empty(),
            "neither Android nor direct-IP IoT peers should be queued for /_hive/topology crawl, got {queue:?}"
        );
        let android = nodes.get("pixel-9").expect("android node present");
        assert!(android.online);
        assert!(
            android.workbench_available,
            "android retains workbench_available for WebUI sidebar chat/tools"
        );
        let esp = nodes.get("esp-lan").expect("direct esp node present");
        assert!(esp.online);
        assert!(!esp.workbench_available);
    }

    #[test]
    fn unmeasured_500ms_prior_is_hidden_while_real_crawl_rtt_is_recorded() {
        let mut nodes = BTreeMap::new();
        let mut edges = BTreeMap::new();
        let mut events = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();

        // Local gateway sees peer-b with router's synthetic 500ms prior (successes == 0).
        ingest_topology(
            RemoteTopology {
                node_id: "node-a".into(),
                advertise: "100.64.0.1:19001".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                uptime_ms: 1000,
                inflight: 0,
                workbench_available: true,
                relay_connected: true,
                capabilities: vec!["spawn.agent".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                peers: vec![RemotePeerView {
                    id: "node-b".into(),
                    endpoint: "anixh://100.64.0.2:19001".into(),
                    scheme: "anixh".into(),
                    capabilities: vec!["spawn.agent".into()],
                    labels: BTreeMap::new(),
                    taints: Vec::new(),
                    dynamic: true,
                    enabled: true,
                    cost_tier: 1,
                    inflight: 0,
                    ewma_latency_ms: 500.0,
                    successes: 0,
                    failures: 0,
                    pheromones: BTreeMap::new(),
                }],
                recent_events: Vec::new(),
            },
            Some("node-a"),
            None,
            &mut nodes,
            &mut edges,
            &mut events,
            &mut visited,
            &mut queue,
        );

        let b_before = nodes.get("node-b").expect("node-b present");
        assert_eq!(
            b_before.ewma_latency_ms, None,
            "synthetic 500ms router prior must not leak into MeshNode"
        );
        let edge_before = edges
            .get(&("node-a".to_owned(), "node-b".to_owned()))
            .expect("edge present");
        assert_eq!(
            edge_before.ewma_latency_ms, 0.0,
            "synthetic 500ms router prior must not leak into MeshEdge"
        );

        // Now crawler fetches node-b's topology with measured RTT = 23.0ms.
        ingest_topology(
            RemoteTopology {
                node_id: "node-b".into(),
                advertise: "100.64.0.2:19001".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                uptime_ms: 500,
                inflight: 0,
                workbench_available: true,
                relay_connected: true,
                capabilities: vec!["spawn.agent".into()],
                labels: BTreeMap::new(),
                taints: Vec::new(),
                peers: Vec::new(),
                recent_events: Vec::new(),
            },
            Some("node-a"),
            Some(23.0),
            &mut nodes,
            &mut edges,
            &mut events,
            &mut visited,
            &mut queue,
        );

        let b_after = nodes.get("node-b").expect("node-b present");
        assert_eq!(b_after.ewma_latency_ms, Some(23.0));
        let edge_after = edges
            .get(&("node-a".to_owned(), "node-b".to_owned()))
            .expect("edge present");
        assert_eq!(edge_after.ewma_latency_ms, 23.0);
    }
}
