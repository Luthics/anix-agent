//! `anix-tui` — Lightweight Layer 3 POSIX interactive terminal workbench for the Anix OS Agent kernel.

pub mod app;
pub mod cli;
pub mod input;
pub mod markdown;
pub mod statusbar;
pub mod update;

pub use workbench_core::{
    approve, config, hostclient, import, lockfile, mirror, models, platform, pricing, session,
    wal_view, workbench, worker, worktree,
};
pub use workbench_proto as proto;
