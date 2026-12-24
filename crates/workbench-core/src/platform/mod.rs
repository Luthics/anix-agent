//! Cross-platform OS abstraction boundary for `anix-agent` (Layer 3).
//!
//! All OS-specific primitives — filesystem permissions/symlinks, paths, signals/processes,
//! local IPC (`ApprovalServer`/`approve-wrap`), `anix` trace streaming (`--trace-fd` / Named Pipe),
//! system telemetry, local wall-clock timezone, and terminal flush quirks — live behind this
//! module so business modules stay completely OS-agnostic.

pub mod process_tree;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{
    ChildTreeGuard, LocalIpcServer, LocalIpcStream, PreparedTrace, StopSignal, atomic_install_exec,
    canonicalize_display, clear_tty_flusho, copy_or_symlink, default_editor, default_runtime_dir,
    default_shell, detect_hostname, discover_home_dir, enable_builtin_hook, ensure_dir_0700,
    exec_or_run_command, init_console, is_executable, is_hook_masked, local_time_hm_hms,
    local_tz_offset_secs, mask_hook, null_device, open_exec_file, open_private_file, pid_is_alive,
    resolve_exe_candidate, run_external_editor, sample_cpu_pct, sample_load_1m, sample_mem_pct,
    signal_pid, supports_job_suspend, suspend_self_to_shell,
};

#[cfg(windows)]
pub use windows::{
    ChildTreeGuard, LocalIpcServer, LocalIpcStream, PreparedTrace, StopSignal, atomic_install_exec,
    canonicalize_display, clear_tty_flusho, copy_or_symlink, default_editor, default_runtime_dir,
    default_shell, detect_hostname, discover_home_dir, enable_builtin_hook, ensure_dir_0700,
    exec_or_run_command, init_console, is_executable, is_hook_masked, local_time_hm_hms,
    local_tz_offset_secs, mask_hook, null_device, open_exec_file, open_private_file, pid_is_alive,
    resolve_exe_candidate, run_external_editor, sample_cpu_pct, sample_load_1m, sample_mem_pct,
    signal_pid, supports_job_suspend, suspend_self_to_shell,
};
