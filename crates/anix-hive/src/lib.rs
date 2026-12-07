//! Layer 4 pluggable Hive / Any-Connect / Auto-Pathfinding Agent Mesh Router for Anix.

pub mod cli;
pub mod daemon;
pub mod maildir;
pub mod mesh_http;
pub mod registry;
pub mod spawner;
pub mod stack;
pub mod transport;

pub use daemon::{DaemonConfig, HiveGateway};
pub use hive_router::{
    Endpoint, HiveRouter, LogicalTarget, MaildirEnvelope, MaildirHeaders, MatchKind, PeerCard,
    RankedCandidate, ReplyAction, RouteAction, RouterConfig, RoutingMeta,
};
pub use mesh_http::{
    MeshHttpServer, MeshSharedState, PeerAnnouncement, RouteEventRecord, TopologyPeerView,
    TopologySnapshot, WakeSignal, build_mesh_router,
};
pub use spawner::{AgentSpawner, ManagedAgentInfo, SpawnerConfig};
pub use stack::{
    HiveStackConfig, ServiceSection, SpawnerSection, WebUiSection, install_shutdown_handler,
    resolve_default_config_path, run_stack, starter_config_toml, user_config_path,
};
pub use transport::{DeliveryOutcome, TransportDispatcher};
