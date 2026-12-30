//! `workbench-host` — Single-Source-of-Truth headless workbench engine and UDS attach server.
//!
//! Decoupled from Axum/HTTP/WebUI so TUI, WebUI, and future native Desktop clients all share
//! one authoritative session/worker/timeline/approval/elicitation state machine.

pub mod attach;
pub mod engine;
mod sleep_guard;

pub use anix_acp::mux::MuxServerProcessInfo;
pub use attach::{HostSocket, serve};
pub use engine::{
    BusySessionInfo, DrainStatus, EngineConfig, EngineRuntimeInventory, EngineSessionRuntimeInfo,
    EngineWorkerRuntimeInfo, IdempotentMessageBegin, PromptSubmission, PromptSubmitOutcome,
    RecoverSessionOutcome, SessionDeliveryProbe, SessionIdleMetrics, StoredMedia, WorkbenchEngine,
};
