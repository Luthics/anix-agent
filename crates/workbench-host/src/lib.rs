//! `workbench-host` — Single-Source-of-Truth headless workbench engine and UDS attach server.
//!
//! Decoupled from Axum/HTTP/WebUI so TUI, WebUI, and future native Desktop clients all share
//! one authoritative session/worker/timeline/approval/elicitation state machine.

pub mod attach;
pub mod engine;
pub mod hitl_bridge;
mod sleep_guard;

pub use attach::{HostSocket, serve};
pub use engine::{
    EngineConfig, IdempotentMessageBegin, PromptSubmission, SessionDeliveryProbe, StoredMedia,
    WorkbenchEngine,
};
pub use hitl_bridge::{HitlApprovalBridge, HitlError};
