//! Re-export of [`workbench_client::ThinHostClient`] as [`HostClient`] for backwards compatibility
//! with `workbench-core` and `anix-web`.

pub use workbench_client::{
    ClientEvent, ClientLinkState, ConnectedHostInfo, ENV_HOST_SOCKET, ReconnectClient,
    ThinHostClient as HostClient, WakeCallback, backoff_for_attempt, read_loopback_descriptor,
};
