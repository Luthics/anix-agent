//! Layer 4 pluggable Hive / Any-Connect / Auto-Pathfinding Agent Mesh Router for Anix.

pub mod cli;
pub mod crawler;
pub mod daemon;
pub mod egress;
pub mod maildir;
pub mod mesh_http;
pub mod net;
pub mod notifications;
pub mod reconciler;
pub mod registry;
pub mod relay;
pub mod spawner;
pub mod stack;
pub mod transport;

pub use crawler::{
    GlobalMeshView, MeshEdge, MeshEvent, MeshNode, crawl_mesh, crawl_mesh_from_shared,
    is_edge_device_peer, is_light_iot_peer, normalize_host_port, resolve_node_http_addr,
    subscribe_upstream_sse, subscribe_upstream_sse_pq,
};
pub use daemon::{DaemonConfig, HiveGateway};
pub use egress::{EgressProvider, LlmEgressService};
pub use hive_auth;
pub use hive_router::{
    Endpoint, HiveRouter, LogicalTarget, MaildirEnvelope, MaildirHeaders, MatchKind, PeerCard,
    RankedCandidate, ReplyAction, RouteAction, RouterConfig, RoutingMeta,
};
pub use mesh_http::{
    KnownPeerHint, LocalPeerCmd, MeshHttpServer, MeshSharedState, NetworkReloadConfig,
    PeerAnnouncement, RegisterPeerPayload, RouteEventRecord, TopologyPeerView, TopologySnapshot,
    WakeSignal, build_mesh_router, is_hop_by_hop_header,
};
pub use notifications::{NotificationRecord, NotificationStore, NotifyPayload};
pub use reconciler::{
    DeploymentPlanAction, DeploymentSpec, HiveReconciler, PlanChangeKind, RestartPolicy,
    compute_deployment_plan,
};
pub use relay::{
    RelayClientHandle, RelayEndpointStatus, RelayFrame, RelayHttpResponse, RelayHub, RelayPeerInfo,
    RelaySelfInfo, RelayWsClientStream, build_relay_router, run_relay_server,
};
pub use spawner::{AgentSpawner, ManagedAgentInfo, SpawnerConfig};
pub use stack::{
    HiveStackConfig, ServiceSection, SpawnerSection, WebUiSection, install_shutdown_handler,
    resolve_default_config_path, run_stack, starter_config_toml, user_config_path,
};
pub use transport::{DeliveryOutcome, TransportDispatcher};
