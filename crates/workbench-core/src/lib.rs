//! `workbench-core` — Pure-`std` Layer 3 headless workbench engine for Anix.
//!
//! Strictly free of terminal (`ratatui`/`crossterm`) and async web (`tokio`/`axum`) dependencies
//! so `anix-agent`, `anix-web`, and Tauri Desktop share one runtime, WAL reader, pricing engine,
//! session store, worktree manager, and approval protocol.

pub mod approve;
pub mod async_questions;
pub mod attention;
pub mod auth_config;
pub mod bot_dream;
pub mod bot_memory;
pub mod bots;
pub mod cluster_config;
pub mod config;
pub mod hostclient;
pub mod import;
pub mod inflight;
pub mod lockfile;
pub mod models;
pub mod node_config;
pub mod peer_store;
pub mod platform;
pub mod plugins;
pub mod pricing;
pub mod retention;
pub mod session;
pub mod statusbar_presets;
pub mod usage_stats;
pub mod wal_view;
pub mod workbench;
pub mod worker;
pub mod worktree;

pub use workbench_proto as proto;
