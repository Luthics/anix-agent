//! `anix-acp` — Layer 4 Agent Client Protocol (ACP) Maildir Peer Bridge, capability probe,
//! and vendor launch profiles for Anix.

pub mod bridge;
pub mod cli;
pub mod client;
pub mod maildir;
pub mod mcp;
mod mcp_schema;
pub mod mux;
pub mod probe;
pub mod profiles;
pub mod supervisor;
mod supervisor_discovery;
