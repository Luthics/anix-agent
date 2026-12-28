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

/// Extract the owning daemon PID from a managed runtime socket filename:
/// - `ap-<pid>-<suffix>.sock` (`ApprovalServer` / `LocalIpcServer`)
/// - `mux-<pid>-<key>.sock` (`AcpMuxPool`)
/// - `anix-mux-<pid>-<suffix>.sock` (`AcpMuxPool` `/tmp` short-path fallback)
pub fn parse_runtime_socket_pid(file_name: &str) -> Option<u32> {
    if !file_name.ends_with(".sock") {
        return None;
    }
    let rest = file_name
        .strip_prefix("ap-")
        .or_else(|| file_name.strip_prefix("mux-"))
        .or_else(|| file_name.strip_prefix("anix-mux-"))?;
    let (pid_str, tail) = rest.split_once('-')?;
    if pid_str.is_empty() || tail.is_empty() {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

/// Remove stale `ap-<dead_pid>-*.sock` and `mux-<dead_pid>-*.sock` sockets left behind by
/// crashed/SIGKILL'd daemons inside `runtime_dir` (and the fallback `default_runtime_dir()`
/// when different). Never deletes sockets belonging to the current process or any live PID.
pub fn cleanup_orphan_runtime_sockets(runtime_dir: &std::path::Path) -> usize {
    let mut dirs = vec![runtime_dir.to_path_buf()];
    let fallback = default_runtime_dir();
    if fallback != runtime_dir {
        dirs.push(fallback);
    }
    cleanup_orphan_runtime_sockets_in_dirs(&dirs)
}

/// Internal directory-scoped variant (also used by unit tests to keep test sandboxes isolated).
pub fn cleanup_orphan_runtime_sockets_in_dirs(dirs: &[std::path::PathBuf]) -> usize {
    let self_pid = std::process::id();
    let mut removed = 0usize;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(pid) = parse_runtime_socket_pid(name_str) else {
                continue;
            };
            if pid == self_pid || pid_is_alive(pid) {
                continue;
            }
            if std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_runtime_socket_pid_matches_managed_prefixes_only() {
        assert_eq!(parse_runtime_socket_pid("ap-12345-ab12cd.sock"), Some(12345));
        assert_eq!(parse_runtime_socket_pid("mux-7006-agy-yolo.sock"), Some(7006));
        assert_eq!(
            parse_runtime_socket_pid("anix-mux-999-a1b2c3-agy.sock"),
            Some(999)
        );
        assert_eq!(parse_runtime_socket_pid("host.web.sock"), None);
        assert_eq!(parse_runtime_socket_pid("ap-0-abc.sock"), None);
        assert_eq!(parse_runtime_socket_pid("ap-notapid-abc.sock"), None);
        assert_eq!(parse_runtime_socket_pid("ap-12345-abc.tmp"), None);
    }

    #[test]
    fn cleanup_orphan_runtime_sockets_removes_only_dead_pid_sockets() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-orphan-sock-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).expect("create temp dir");

        // Find a guaranteed-dead PID (high unused value; probe to be certain on any OS).
        let mut dead_pid = 4_000_001u32;
        while pid_is_alive(dead_pid) && dead_pid < 4_000_500 {
            dead_pid += 1;
        }
        assert!(!pid_is_alive(dead_pid), "expected an unused dead PID");

        let live_pid = std::process::id();
        let dead_ap = tmp.join(format!("ap-{dead_pid}-dead01.sock"));
        let dead_mux = tmp.join(format!("mux-{dead_pid}-agy-abc.sock"));
        let live_ap = tmp.join(format!("ap-{live_pid}-live01.sock"));
        let live_mux = tmp.join(format!("mux-{live_pid}-agy-abc.sock"));
        let unrelated = tmp.join("host.web.sock");

        for p in [&dead_ap, &dead_mux, &live_ap, &live_mux, &unrelated] {
            std::fs::write(p, b"").expect("touch test socket file");
        }

        let removed = cleanup_orphan_runtime_sockets_in_dirs(&[tmp.clone()]);
        assert_eq!(removed, 2);
        assert!(!dead_ap.exists(), "dead ap socket should be removed");
        assert!(!dead_mux.exists(), "dead mux socket should be removed");
        assert!(live_ap.exists(), "live ap socket must NEVER be removed");
        assert!(live_mux.exists(), "live mux socket must NEVER be removed");
        assert!(unrelated.exists(), "unrelated socket must NEVER be removed");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
