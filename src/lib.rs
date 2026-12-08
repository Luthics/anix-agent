//! `anix-agent` — Unified Layer 3–4 POSIX Agent Workbench & Mesh platform for the Anix OS Agent kernel.

pub mod app;
pub mod cli;
pub mod input;
pub mod markdown;
pub mod statusbar;
pub mod update;

pub use workbench_core::{
    approve, config, hostclient, import, lockfile, models, platform, pricing, session, wal_view,
    workbench, worker, worktree,
};
pub use workbench_proto as proto;
