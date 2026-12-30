//! Layer 4 pluggable Hive / Any-Connect / Auto-Pathfinding Agent Mesh Router for Anix.

pub mod capabilities;
pub mod cli;
pub mod cp;
pub mod crawler;
pub mod daemon;
pub mod maildir;
mod mesh_client;
pub mod mesh_http;
pub mod net;
pub mod notifications;
pub mod registry;
pub mod relay;
pub mod spawner;
pub mod stack;
pub mod transport;
pub mod ws_bridge;

pub use capabilities::{
    CAP_PROVIDER_LABEL_PREFIX, CapabilityMatch, CapabilityQuery, decode_cap_provider_label,
    encode_cap_provider_label, find_in_topology, format_matches_summary, parse_find_query_string,
    parse_label_selector, strip_internal_labels,
};
pub use crawler::{
    GlobalMeshView, MeshEdge, MeshEvent, MeshNode, crawl_mesh, crawl_mesh_from_shared,
    is_edge_device_peer, is_light_iot_peer, normalize_host_port, resolve_node_http_addr,
    subscribe_upstream_sse, subscribe_upstream_sse_pq,
};
pub use daemon::{DaemonConfig, HiveGateway, WorkflowTriggerRequest};
pub use hive_auth;
pub use hive_router::{
    Endpoint, HiveRouter, LogicalTarget, MaildirEnvelope, MaildirHeaders, MatchKind, PeerCard,
    RankedCandidate, ReplyAction, RouteAction, RouterConfig, RoutingMeta,
};
pub use mesh_http::{
    KnownPeerHint, LocalPeerCmd, MeshHttpServer, MeshSharedState, MeshTransportKind,
    NetworkReloadConfig, PeerAnnouncement, RegisterPeerPayload, RouteEventRecord, TopologyPeerView,
    TopologySnapshot, WakeSignal, build_mesh_router, is_hop_by_hop_header,
};
pub use notifications::{NotificationRecord, NotificationStore, NotifyPayload};
pub use relay::{
    RelayClientHandle, RelayEndpointStatus, RelayFrame, RelayHttpResponse, RelayHub, RelayPeerInfo,
    RelaySelfInfo, RelayWsClientStream, build_relay_router, run_relay_server,
    run_relay_server_with_options,
};
pub use spawner::{AgentSpawner, ManagedAgentInfo, SpawnerConfig};
pub use stack::{
    HiveStackConfig, SpawnerSection, install_shutdown_handler, resolve_default_config_path,
    starter_config_toml, user_config_path,
};
pub use transport::{DeliveryOutcome, TransportDispatcher};
pub use ws_bridge::{WsForwardDecision, map_tungstenite_http_err, pump_axum_tungstenite_ws};
