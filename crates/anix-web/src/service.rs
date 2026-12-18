//! Unified user-level OS login service & detached background lifecycle for `anix-agent daemon`.
//!
//! No `sudo` / administrator privileges required:
//! - macOS:   `launchd` User LaunchAgent (`~/Library/LaunchAgents/dev.anix.agent.plist`)
//! - Linux:   `systemd --user` (`~/.config/systemd/user/anix-agent.service`)
//! - Windows: Task Scheduler (`ONLOGON` user task `AnixAgentDaemon`)
//!
//! All lifecycle verbs live under `anix-agent daemon` (`start`, `stop`, `restart`, `status`,
//! `install`, `uninstall`), ensuring a single daemon process and `host.lock` across TUI,
//! WebUI, Hive CLI, and OS login autostart.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use workbench_core::hostclient::HostClient;
use workbench_core::platform::{StopSignal, pid_is_alive, signal_pid};

#[allow(dead_code)]
struct OsServiceTarget {
    launchd_label: &'static str,
    systemd_user_unit: &'static str,
    systemd_system_candidates: &'static [&'static str],
    windows_task: &'static str,
    vbs_filename: &'static str,
    description: &'static str,
    systemd_deps: &'static str,
    label_kind: &'static str,
    unix_mode_0600: bool,
    restart_via_kickstart: bool,
}

const DAEMON_TARGET: OsServiceTarget = OsServiceTarget {
    launchd_label: "dev.anix.agent",
    systemd_user_unit: "anix-agent.service",
    systemd_system_candidates: &["anix-agent-daemon.service", "anix-agent.service"],
    windows_task: "AnixAgentDaemon",
    vbs_filename: "launch-daemon.vbs",
    description: "Anix Agent Unified Daemon (Workbench + Embedded Hive Mesh)",
    systemd_deps: "network-online.target",
    label_kind: "daemon",
    unix_mode_0600: false,
    restart_via_kickstart: true,
};

const WEB_TARGET: OsServiceTarget = OsServiceTarget {
    launchd_label: "dev.anix.agent.web",
    systemd_user_unit: "anix-agent-web.service",
    systemd_system_candidates: &["anix-agent-web.service"],
    windows_task: "AnixAgentWeb",
    vbs_filename: "launch-web.vbs",
    description: "Anix Agent WebUI Proxy Gateway",
    systemd_deps: "network-online.target anix-agent.service",
    label_kind: "web",
    unix_mode_0600: true,
    restart_via_kickstart: false,
};

#[cfg(target_os = "linux")]
const SYSTEMD_SYSTEM_BACKEND: &str = "systemd (system)";

#[cfg(target_os = "linux")]
fn linux_system_unit_path(candidates: &[&str]) -> Option<(String, PathBuf)> {
    const DIRS: &[&str] = &[
        "/etc/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
    ];
    for unit in candidates {
        for dir in DIRS {
            let p = Path::new(dir).join(unit);
            if p.is_file() {
                return Some(((*unit).to_owned(), p));
            }
        }
    }
    None
}

/// Redirect standard output and error handles to `log_path` inside `--service` processes on Windows
/// so hidden VBS launchers can invoke `anix-agent.exe` directly without a `cmd.exe` shell wrapper
/// (avoiding `%VAR%` path expansion while preserving full crash/error logs).
pub fn redirect_service_stdio_to_log(log_path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
        const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
        unsafe extern "system" {
            fn SetStdHandle(n_std_handle: u32, h_handle: isize) -> i32;
        }
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
        {
            let h = file.into_raw_handle() as isize;
            // SAFETY: Intentionally leaks the opened append-only log handle for the lifetime of
            // the background service process so stdout/stderr remain valid until exit.
            unsafe {
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, h);
                let _ = SetStdHandle(STD_ERROR_HANDLE, h);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = log_path;
    }
}

/// Summary of OS login-service registration state.
#[derive(Debug, Clone)]
pub struct ServiceInfo {
    pub installed: bool,
    pub backend: &'static str,
    pub path: Option<PathBuf>,
}

fn os_service_info_for(target: &OsServiceTarget) -> ServiceInfo {
    #[cfg(target_os = "macos")]
    {
        let p = macos_plist_path_for(target);
        let installed = p.as_ref().is_some_and(|path| path.is_file());
        ServiceInfo {
            installed,
            backend: "launchd",
            path: p,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let p = linux_unit_path_for(target);
        if p.as_ref().is_some_and(|path| path.is_file()) {
            return ServiceInfo {
                installed: true,
                backend: "systemd --user",
                path: p,
            };
        }
        if let Some((_, sys_path)) = linux_system_unit_path(target.systemd_system_candidates) {
            return ServiceInfo {
                installed: true,
                backend: SYSTEMD_SYSTEM_BACKEND,
                path: Some(sys_path),
            };
        }
        ServiceInfo {
            installed: false,
            backend: "systemd --user",
            path: p,
        }
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(target.windows_task) {
            return ServiceInfo {
                installed: true,
                backend: "Task Scheduler",
                path: None,
            };
        }
        let startup = windows_startup_vbs_path(target.windows_task);
        if startup.as_ref().is_some_and(|p| p.is_file()) {
            return ServiceInfo {
                installed: true,
                backend: "Startup folder",
                path: startup,
            };
        }
        ServiceInfo {
            installed: false,
            backend: "Task Scheduler / Startup",
            path: None,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = target;
        ServiceInfo {
            installed: false,
            backend: "unsupported",
            path: None,
        }
    }
}

/// Inspect whether `anix-agent daemon` is currently registered as a user-level OS service.
pub fn service_info() -> ServiceInfo {
    os_service_info_for(&DAEMON_TARGET)
}

#[cfg(windows)]
fn clear_std_handle_inheritance() {
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn SetHandleInformation(h_object: isize, dw_mask: u32, dw_flags: u32) -> i32;
    }
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: Clearing `HANDLE_FLAG_INHERIT` on this process's standard handles only marks
        // them non-inheritable for child processes so detached background daemons do not hold
        // a caller's stdout/stderr pipes open forever on Windows.
        unsafe {
            let h = GetStdHandle(id);
            if h != 0 && h != -1 {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Spawn `anix-agent daemon` detached in the background (survives terminal close / `SIGHUP`)
/// and wait up to 4 seconds for `sock_path` to become ready.
pub fn spawn_detached_daemon(sock_path: &Path) -> Result<(), String> {
    spawn_detached_daemon_with_cwd(sock_path, None)
}

/// Spawn `anix-agent daemon` detached using an explicit `--cwd` (or saved daemon cwd / current dir).
pub fn spawn_detached_daemon_with_cwd(
    sock_path: &Path,
    explicit_cwd: Option<&Path>,
) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate `anix-agent` executable: {e}"))?;
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create state dir `{}`: {e}", parent.display()))?;
    }

    let mut cmd = Command::new(exe);
    cmd.arg("daemon").arg("--socket").arg(sock_path);
    if let Some(cwd) = resolve_effective_daemon_cwd(sock_path, explicit_cwd)
        .or_else(|| std::env::current_dir().ok())
    {
        cmd.arg("--cwd").arg(cwd);
    }

    let stderr_io = sock_path
        .parent()
        .and_then(|dir| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("daemon.log"))
                .ok()
        })
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_io);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches the daemon into its own session.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        clear_std_handle_inheritance();
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn()
        .map_err(|e| format!("failed spawning background `anix-agent daemon`: {e}"))?;

    wait_for_socket_ready(sock_path, Duration::from_secs(6))
}

pub fn wait_for_socket_ready(sock_path: &Path, timeout: Duration) -> Result<(), String> {
    let web_sock = HostClient::web_socket_path(sock_path);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let host_ok = HostClient::try_connect(sock_path).is_some();
        let web_ok = crate::proxy::is_web_socket_alive_blocking(&web_sock);
        if host_ok && web_ok {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(40));
    }
    let log = daemon_log_path(sock_path);
    if let Some(tail) = read_log_tail(&log, 8) {
        Err(format!(
            "timed out waiting for `anix-agent daemon` socket at `{}` (see `{}`):\n{tail}",
            sock_path.display(),
            log.display()
        ))
    } else {
        Err(format!(
            "timed out waiting for `anix-agent daemon` socket at `{}` (see `{}`)",
            sock_path.display(),
            log.display()
        ))
    }
}

/// Start the OS service if installed (auto-refreshing stale legacy launchers), otherwise spawn detached.
pub fn start_daemon(sock_path: &Path) -> Result<&'static str, String> {
    start_daemon_with_cwd(sock_path, None)
}

pub fn start_daemon_with_cwd(
    sock_path: &Path,
    explicit_cwd: Option<&Path>,
) -> Result<&'static str, String> {
    if HostClient::try_connect(sock_path).is_some() {
        return Ok("already running");
    }
    let info = service_info();
    if info.installed {
        let is_system_unit = info.backend == "systemd (system)";
        if !is_system_unit && daemon_os_service_needs_refresh(sock_path) {
            let cwd = resolve_effective_daemon_cwd(sock_path, explicit_cwd);
            let refreshed = install_os_service(sock_path, cwd.as_deref())?;
            return Ok(refreshed.backend);
        }
        os_service_start()?;
        wait_for_socket_ready(sock_path, Duration::from_secs(6))?;
        return Ok(info.backend);
    }
    spawn_detached_daemon_with_cwd(sock_path, explicit_cwd)?;
    Ok("detached")
}

/// Stop the OS service cleanly if installed (preventing `KeepAlive` respawn).
/// Returns `Ok(true)` if an OS service handled the stop, `Ok(false)` if not installed.
pub fn stop_os_service_if_installed() -> Result<bool, String> {
    if !service_info().installed {
        return Ok(false);
    }
    os_service_stop()?;
    Ok(true)
}

/// Restart the OS service if installed. Returns `Ok(true)` if handled by OS service.
pub fn restart_os_service_if_installed(sock_path: &Path) -> Result<bool, String> {
    if !service_info().installed {
        return Ok(false);
    }
    os_service_restart()?;
    wait_for_socket_ready(sock_path, Duration::from_secs(6))?;
    Ok(true)
}

fn install_os_service_unit(
    target: &OsServiceTarget,
    exe: &Path,
    cli_args: &[String],
    cwd: Option<&Path>,
    log_path: &Path,
    state_dir: &Path,
    systemd_quote_args: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = (state_dir, systemd_quote_args);
        let plist_path = macos_plist_path_for(target)
            .ok_or_else(|| "cannot resolve `$HOME/Library/LaunchAgents`".to_owned())?;
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        let path_env = std::env::var("PATH")
            .unwrap_or_else(|_| "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".into());
        let plist = render_macos_plist_for(target, exe, cli_args, cwd, log_path, &path_env);
        fs::write(&plist_path, plist)
            .map_err(|e| format!("failed writing `{}`: {e}", plist_path.display()))?;
        if target.unix_mode_0600 {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o600));
        }

        let domain = macos_gui_domain();
        let _ = Command::new("launchctl")
            .args(["bootout", &domain])
            .arg(&plist_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let out = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&plist_path)
            .output()
            .map_err(|e| format!("failed running `launchctl bootstrap`: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(format!("`launchctl bootstrap` failed: {stderr}"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let _ = (log_path, state_dir);
        let unit_path = linux_unit_path_for(target)
            .ok_or_else(|| "cannot resolve `~/.config/systemd/user`".to_owned())?;
        if let Some(parent) = unit_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        let path_env =
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
        let unit = render_linux_systemd_unit_for(
            target,
            exe,
            cli_args,
            cwd,
            &path_env,
            systemd_quote_args,
        );
        fs::write(&unit_path, unit)
            .map_err(|e| format!("failed writing `{}`: {e}", unit_path.display()))?;
        if target.unix_mode_0600 {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&unit_path, fs::Permissions::from_mode(0o600));
        }

        run_cmd("systemctl", &["--user", "daemon-reload"])?;
        run_cmd(
            "systemctl",
            &["--user", "enable", "--now", target.systemd_user_unit],
        )
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (log_path, systemd_quote_args);
        let work_dir = cwd
            .map(Path::to_path_buf)
            .or_else(workbench_core::platform::discover_home_dir)
            .unwrap_or_else(|| state_dir.to_path_buf());
        let vbs_path = state_dir.join(target.vbs_filename);
        let vbs = build_windows_hidden_launcher_vbs(exe, cli_args, &work_dir, None);
        let vbs_bytes = encode_utf16le_with_bom(&vbs);
        fs::write(&vbs_path, &vbs_bytes)
            .map_err(|e| format!("failed writing `{}`: {e}", vbs_path.display()))?;
        let tr = format!("wscript.exe //B //NoLogo \"{}\"", vbs_path.display());
        if run_cmd(
            "schtasks",
            &[
                "/Create",
                "/SC",
                "ONLOGON",
                "/TN",
                target.windows_task,
                "/TR",
                &tr,
                "/F",
            ],
        )
        .is_ok()
        {
            if let Some(startup) = windows_startup_vbs_path(target.windows_task) {
                let _ = fs::remove_file(startup);
            }
            let _ = run_cmd("schtasks", &["/Run", "/TN", target.windows_task]);
        } else {
            let startup = windows_startup_vbs_path(target.windows_task)
                .ok_or_else(|| "cannot resolve Windows Startup folder (`%APPDATA%`)".to_owned())?;
            if let Some(parent) = startup.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
            }
            fs::write(&startup, &vbs_bytes)
                .map_err(|e| format!("failed writing `{}`: {e}", startup.display()))?;
            launch_windows_vbs(&startup)?;
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (
            target,
            exe,
            cli_args,
            cwd,
            log_path,
            state_dir,
            systemd_quote_args,
        );
        Err("OS login service installation is not supported on this platform".into())
    }
}

fn uninstall_os_service_unit(
    target: &OsServiceTarget,
    state_dir: Option<&Path>,
) -> Result<bool, String> {
    if !os_service_info_for(target).installed {
        return Ok(false);
    }

    #[cfg(target_os = "macos")]
    {
        let _ = state_dir;
        if let Some(plist_path) = macos_plist_path_for(target) {
            let domain = macos_gui_domain();
            let _ = Command::new("launchctl")
                .args(["bootout", &domain])
                .arg(&plist_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = fs::remove_file(&plist_path);
        }
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    {
        let _ = state_dir;
        let _ = run_cmd(
            "systemctl",
            &["--user", "disable", "--now", target.systemd_user_unit],
        );
        if let Some(unit_path) = linux_unit_path_for(target) {
            let _ = fs::remove_file(unit_path);
        }
        let _ = run_cmd("systemctl", &["--user", "daemon-reload"]);
        Ok(true)
    }

    #[cfg(target_os = "windows")]
    {
        if schtask_exists(target.windows_task) {
            let _ = run_cmd("schtasks", &["/End", "/TN", target.windows_task]);
            let _ = run_cmd("schtasks", &["/Delete", "/TN", target.windows_task, "/F"]);
        }
        if let Some(startup) = windows_startup_vbs_path(target.windows_task) {
            let _ = fs::remove_file(startup);
        }
        if let Some(dir) = state_dir {
            let _ = fs::remove_file(dir.join(target.vbs_filename));
        }
        Ok(true)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = state_dir;
        Ok(false)
    }
}

fn os_service_start_for(target: &OsServiceTarget) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let plist_path = macos_plist_path_for(target)
            .ok_or_else(|| "cannot resolve LaunchAgents path".to_owned())?;
        let domain = macos_gui_domain();
        let svc_target = format!("{domain}/{}", target.launchd_label);
        let kick = Command::new("launchctl")
            .args(["kickstart", &svc_target])
            .output()
            .map_err(|e| format!("failed running `launchctl kickstart`: {e}"))?;
        if kick.status.success() {
            return Ok(());
        }
        let boot = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&plist_path)
            .output()
            .map_err(|e| format!("failed running `launchctl bootstrap`: {e}"))?;
        if boot.status.success() {
            Ok(())
        } else {
            Err(format!(
                "`launchctl bootstrap` failed: {}",
                String::from_utf8_lossy(&boot.stderr).trim()
            ))
        }
    }
    #[cfg(target_os = "linux")]
    {
        if linux_unit_path_for(target).is_some_and(|p| p.is_file()) {
            run_cmd("systemctl", &["--user", "start", target.systemd_user_unit])
        } else if let Some((unit, _)) = linux_system_unit_path(target.systemd_system_candidates) {
            run_cmd("systemctl", &["start", &unit])
        } else {
            run_cmd("systemctl", &["--user", "start", target.systemd_user_unit])
        }
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(target.windows_task) {
            run_cmd("schtasks", &["/Run", "/TN", target.windows_task])
        } else if let Some(startup) =
            windows_startup_vbs_path(target.windows_task).filter(|p| p.is_file())
        {
            launch_windows_vbs(&startup)
        } else {
            Err(format!(
                "Windows {} login service is not installed",
                target.label_kind
            ))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = target;
        Err("OS service unsupported on this platform".into())
    }
}

fn os_service_stop_for(target: &OsServiceTarget) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Some(plist_path) = macos_plist_path_for(target) {
            let domain = macos_gui_domain();
            let _ = Command::new("launchctl")
                .args(["bootout", &domain])
                .arg(&plist_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        if linux_unit_path_for(target).is_some_and(|p| p.is_file()) {
            run_cmd("systemctl", &["--user", "stop", target.systemd_user_unit])
        } else if let Some((unit, _)) = linux_system_unit_path(target.systemd_system_candidates) {
            run_cmd("systemctl", &["stop", &unit])
        } else {
            run_cmd("systemctl", &["--user", "stop", target.systemd_user_unit])
        }
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(target.windows_task) {
            let _ = run_cmd("schtasks", &["/End", "/TN", target.windows_task]);
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = target;
        Ok(())
    }
}

fn os_service_restart_for(target: &OsServiceTarget) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if target.restart_via_kickstart {
            let domain = macos_gui_domain();
            let svc_target = format!("{domain}/{}", target.launchd_label);
            let kick = Command::new("launchctl")
                .args(["kickstart", "-k", &svc_target])
                .output()
                .map_err(|e| format!("failed running `launchctl kickstart -k`: {e}"))?;
            if kick.status.success() {
                return Ok(());
            }
        }
        let _ = os_service_stop_for(target);
        os_service_start_for(target)
    }
    #[cfg(target_os = "linux")]
    {
        if linux_unit_path_for(target).is_some_and(|p| p.is_file()) {
            run_cmd(
                "systemctl",
                &["--user", "restart", target.systemd_user_unit],
            )
        } else if let Some((unit, _)) = linux_system_unit_path(target.systemd_system_candidates) {
            run_cmd("systemctl", &["restart", &unit])
        } else {
            run_cmd(
                "systemctl",
                &["--user", "restart", target.systemd_user_unit],
            )
        }
    }
    #[cfg(target_os = "windows")]
    {
        if !target.restart_via_kickstart {
            let _ = os_service_stop_for(target);
            return os_service_start_for(target);
        }
        if schtask_exists(target.windows_task) {
            let _ = run_cmd("schtasks", &["/End", "/TN", target.windows_task]);
            run_cmd("schtasks", &["/Run", "/TN", target.windows_task])
        } else if let Some(startup) =
            windows_startup_vbs_path(target.windows_task).filter(|p| p.is_file())
        {
            launch_windows_vbs(&startup)
        } else {
            Err(format!(
                "Windows {} login service is not installed",
                target.label_kind
            ))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = target;
        Err("OS service unsupported on this platform".into())
    }
}

/// Install and start the user-level OS login service pointing to the current `anix-agent` binary.
///
/// When `cwd` is `Some(dir)`, the OS service starts `anix-agent daemon` with `--cwd <dir>` and
/// sets its working directory to `dir` so remote sessions default to that workspace.
pub fn install_os_service(sock_path: &Path, cwd: Option<&Path>) -> Result<ServiceInfo, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate `anix-agent` executable: {e}"))?;
    let state_dir = sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&state_dir)
        .map_err(|e| format!("cannot create state dir `{}`: {e}", state_dir.display()))?;

    write_daemon_service_config(
        sock_path,
        &DaemonServiceConfig {
            cwd: cwd.map(Path::to_path_buf),
        },
    )?;

    let cli_args = vec![
        "daemon".to_owned(),
        "--service".to_owned(),
        "--socket".to_owned(),
        sock_path.display().to_string(),
    ];
    let log_path = state_dir.join("daemon.log");
    install_os_service_unit(
        &DAEMON_TARGET,
        &exe,
        &cli_args,
        cwd,
        &log_path,
        &state_dir,
        false,
    )?;
    let wait_secs = if cfg!(target_os = "windows") { 12 } else { 6 };
    wait_for_socket_ready(sock_path, Duration::from_secs(wait_secs))?;
    Ok(service_info())
}

/// Stop and uninstall the user-level OS login service.
pub fn uninstall_os_service() -> Result<bool, String> {
    let default_sock = HostClient::default_socket_path();
    uninstall_os_service_unit(&DAEMON_TARGET, default_sock.parent())
}

fn os_service_start() -> Result<(), String> {
    os_service_start_for(&DAEMON_TARGET)
}

fn os_service_stop() -> Result<(), String> {
    os_service_stop_for(&DAEMON_TARGET)
}

fn os_service_restart() -> Result<(), String> {
    os_service_restart_for(&DAEMON_TARGET)
}

/// Whether a `systemctl --user` failure indicates the current background/root process has no
/// reachable user D-Bus session (so callers should safely fall back to detached spawning).
pub fn is_systemd_user_bus_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("d-bus") || lower.contains("connect to bus") || lower.contains("xdg_runtime_dir")
}

#[allow(dead_code)]
fn run_cmd(program: &str, args: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "linux")]
    if program == "systemctl" && args.contains(&"--user") {
        // Headless daemon children (e.g. Fleet upgrades) often inherit neither `XDG_RUNTIME_DIR`
        // nor `DBUS_SESSION_BUS_ADDRESS`. Populate them from `/run/user/<euid>` when present.
        // SAFETY: `geteuid()` is always safe to call on Linux.
        let uid = unsafe { libc::geteuid() };
        let runtime_dir = PathBuf::from(format!("/run/user/{uid}"));
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() && runtime_dir.is_dir() {
            cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
        }
        let bus_path = runtime_dir.join("bus");
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() && bus_path.exists() {
            cmd.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus_path.display()),
            );
        }
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed running `{program}`: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(format!("`{program} {}` failed: {stderr}", args.join(" ")))
    }
}

#[cfg(target_os = "macos")]
fn macos_gui_domain() -> String {
    // SAFETY: `getuid()` is always safe to call on Unix.
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
}

#[cfg(target_os = "macos")]
fn macos_plist_path_for(target: &OsServiceTarget) -> Option<PathBuf> {
    workbench_proto::discover_home_dir().map(|h| {
        h.join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", target.launchd_label))
    })
}

#[cfg(target_os = "linux")]
fn linux_unit_path_for(target: &OsServiceTarget) -> Option<PathBuf> {
    let base = workbench_proto::xdg_config_root()?;
    Some(
        base.join("systemd")
            .join("user")
            .join(target.systemd_user_unit),
    )
}

#[allow(dead_code)]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[allow(dead_code)]
fn render_macos_plist_for(
    target: &OsServiceTarget,
    exe: &Path,
    cli_args: &[String],
    cwd: Option<&Path>,
    log_path: &Path,
    path_env: &str,
) -> String {
    let exe_s = xml_escape(&exe.display().to_string());
    let log_s = xml_escape(&log_path.display().to_string());
    let path_s = xml_escape(path_env);
    let mut arg_lines = format!("        <string>{exe_s}</string>\n");
    for a in cli_args {
        arg_lines.push_str(&format!("        <string>{}</string>\n", xml_escape(a)));
    }
    let cwd_entry = cwd
        .map(|dir| {
            let d = xml_escape(&dir.display().to_string());
            format!("\n    <key>WorkingDirectory</key>\n    <string>{d}</string>")
        })
        .unwrap_or_default();
    let label = target.launchd_label;
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{arg_lines}    </array>{cwd_entry}
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_s}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{log_s}</string>
    <key>StandardErrorPath</key>
    <string>{log_s}</string>
</dict>
</plist>
"#
    )
}

#[allow(dead_code)]
fn render_linux_systemd_unit_for(
    target: &OsServiceTarget,
    exe: &Path,
    cli_args: &[String],
    cwd: Option<&Path>,
    path_env: &str,
    quote_all_args: bool,
) -> String {
    let workdir_line = cwd
        .map(|dir| format!("WorkingDirectory={}\n", dir.display()))
        .unwrap_or_default();
    let rendered_args = if quote_all_args {
        cli_args
            .iter()
            .map(|a| format!("\"{}\"", a.replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        cli_args
            .iter()
            .map(|a| {
                if a.contains('/') || a.contains('\\') || a.contains(' ') {
                    format!("\"{}\"", a.replace('"', "\\\""))
                } else {
                    a.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        r#"[Unit]
Description={}
After={}
Wants={}

[Service]
Type=simple
{workdir_line}ExecStart="{}" {}
Restart=on-failure
RestartSec=2
Environment="PATH={}"

[Install]
WantedBy=default.target
"#,
        target.description,
        target.systemd_deps,
        target.systemd_deps,
        exe.display(),
        rendered_args,
        path_env
    )
}

#[allow(dead_code)]
fn render_macos_plist(
    exe: &Path,
    sock_path: &Path,
    cwd: Option<&Path>,
    log_path: &Path,
    path_env: &str,
) -> String {
    let args = vec![
        "daemon".to_owned(),
        "--service".to_owned(),
        "--socket".to_owned(),
        sock_path.display().to_string(),
    ];
    render_macos_plist_for(&DAEMON_TARGET, exe, &args, cwd, log_path, path_env)
}

#[allow(dead_code)]
fn render_linux_systemd_unit(
    exe: &Path,
    sock_path: &Path,
    cwd: Option<&Path>,
    path_env: &str,
) -> String {
    let args = vec![
        "daemon".to_owned(),
        "--service".to_owned(),
        "--socket".to_owned(),
        sock_path.display().to_string(),
    ];
    render_linux_systemd_unit_for(&DAEMON_TARGET, exe, &args, cwd, path_env, false)
}

/// Persistent service configuration stored at `<state_dir>/daemon-service.json`.
///
/// Decouples OS login launchers (`launchd` / `systemd` / Task Scheduler VBS) from volatile CLI
/// flags so future binary upgrades never fail with `unexpected argument`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonServiceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Persistent service configuration stored at `<state_dir>/web-service.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebServiceConfig {
    #[serde(default = "default_web_bind_str")]
    pub bind: String,
    #[serde(default)]
    pub no_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_ui: Option<PathBuf>,
}

fn default_web_bind_str() -> String {
    "127.0.0.1:3777".to_owned()
}

impl Default for WebServiceConfig {
    fn default() -> Self {
        Self {
            bind: default_web_bind_str(),
            no_auth: false,
            dev_ui: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSiblingRecord {
    pub pid: u32,
    pub bind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_enabled: Option<bool>,
}

/// Runtime metadata written to `<state_dir>/web.json` while `anix-agent web` is running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRuntimeState {
    pub pid: u32,
    pub bind: String,
    pub url: String,
    pub auth_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    /// Other live `anix-agent web` listeners attached to the same host socket (for example
    /// dual `0.0.0.0:<port>` + `127.0.0.1:<port>` listeners on macOS/BSD).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub siblings: Vec<WebSiblingRecord>,
}

/// Configuration for an `anix-agent web` OS service or detached background launch.
#[derive(Debug, Clone)]
pub struct WebServiceSpec {
    pub bind: std::net::SocketAddr,
    pub sock_path: PathBuf,
    pub no_auth: bool,
    pub dev_ui: Option<PathBuf>,
}

impl WebServiceSpec {
    /// Minimal, version-stable CLI invocation baked into OS login launchers.
    /// Runtime options (`bind`, `no_auth`, `dev_ui`) are loaded from `<state_dir>/web-service.json`.
    pub fn service_cli_args(&self) -> Vec<String> {
        vec![
            "web".to_owned(),
            "--service".to_owned(),
            "--socket".to_owned(),
            self.sock_path.display().to_string(),
        ]
    }

    /// Explicit CLI invocation used for non-service detached spawns.
    pub fn cli_args(&self) -> Vec<String> {
        let mut args = vec![
            "web".to_owned(),
            "--bind".to_owned(),
            self.bind.to_string(),
            "--socket".to_owned(),
            self.sock_path.display().to_string(),
        ];
        if self.no_auth {
            args.push("--no-auth".to_owned());
        }
        if let Some(ref dev) = self.dev_ui {
            args.push("--dev-ui".to_owned());
            args.push(dev.display().to_string());
        }
        args
    }

    pub fn to_service_config(&self) -> WebServiceConfig {
        WebServiceConfig {
            bind: self.bind.to_string(),
            no_auth: self.no_auth,
            dev_ui: self.dev_ui.clone(),
        }
    }
}

pub fn daemon_log_path(sock_path: &Path) -> PathBuf {
    sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("daemon.log")
}

pub fn daemon_service_config_path(sock_path: &Path) -> PathBuf {
    sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("daemon-service.json")
}

pub fn web_service_config_path(sock_path: &Path) -> PathBuf {
    sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("web-service.json")
}

fn read_json_service_config<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_json_service_config<T: Serialize>(
    path: &Path,
    cfg: &T,
    label: &str,
    mode_0600: bool,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create state dir `{}`: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("failed serializing {label} service config: {e}"))?;
    fs::write(path, json).map_err(|e| format!("failed writing `{}`: {e}", path.display()))?;
    #[cfg(unix)]
    if mode_0600 {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = mode_0600;
    Ok(())
}

pub fn read_daemon_service_config(sock_path: &Path) -> Option<DaemonServiceConfig> {
    read_json_service_config(&daemon_service_config_path(sock_path))
}

pub fn write_daemon_service_config(
    sock_path: &Path,
    cfg: &DaemonServiceConfig,
) -> Result<(), String> {
    write_json_service_config(&daemon_service_config_path(sock_path), cfg, "daemon", false)
}

pub fn read_web_service_config(sock_path: &Path) -> Option<WebServiceConfig> {
    read_json_service_config(&web_service_config_path(sock_path))
}

pub fn write_web_service_config(sock_path: &Path, cfg: &WebServiceConfig) -> Result<(), String> {
    write_json_service_config(&web_service_config_path(sock_path), cfg, "web", true)
}

use crate::service_launcher::tokenize_launcher_args;
pub use crate::service_launcher::{
    encode_utf16le_with_bom, launcher_text_needs_refresh, parse_launcher_socket,
};

/// Resolve the socket path owned by an installed Web OS launcher, falling back to `default_sock`.
pub fn resolve_installed_web_socket(default_sock: &Path) -> PathBuf {
    installed_web_launcher_text(default_sock)
        .as_deref()
        .and_then(parse_launcher_socket)
        .unwrap_or_else(|| default_sock.to_path_buf())
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn read_text_auto_encoding(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return Ok(String::from_utf16_lossy(&u16s));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return Ok(String::from_utf16_lossy(&u16s));
    }
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    Ok(String::from_utf8_lossy(slice).into_owned())
}

fn installed_launcher_text_for(target: &OsServiceTarget, sock_path: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let _ = sock_path;
        fs::read_to_string(macos_plist_path_for(target)?).ok()
    }
    #[cfg(target_os = "linux")]
    {
        let _ = sock_path;
        if let Some(p) = linux_unit_path_for(target).filter(|p| p.is_file()) {
            return fs::read_to_string(p).ok();
        }
        linux_system_unit_path(target.systemd_system_candidates)
            .and_then(|(_, p)| fs::read_to_string(p).ok())
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = sock_path.parent() {
            let vbs = dir.join(target.vbs_filename);
            if let Ok(raw) = read_text_auto_encoding(&vbs) {
                return Some(raw);
            }
        }
        read_text_auto_encoding(&windows_startup_vbs_path(target.windows_task)?).ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (target, sock_path);
        None
    }
}

fn installed_web_launcher_text(sock_path: &Path) -> Option<String> {
    installed_launcher_text_for(&WEB_TARGET, sock_path)
}

fn installed_daemon_launcher_text(sock_path: &Path) -> Option<String> {
    installed_launcher_text_for(&DAEMON_TARGET, sock_path)
}

/// Returns `true` when the installed Web OS login service launcher is stale (e.g. pre-`--service`
/// legacy flags like `--proxy-only`, moved binary, or legacy `cmd.exe` Windows wrapper) and should
/// be transparently rewritten on start/restart/upgrade.
pub fn web_os_service_needs_refresh(sock_path: &Path) -> bool {
    let Some(raw) = installed_web_launcher_text(sock_path) else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let marker = if cfg!(target_os = "windows") {
        Some("anix-service-v2")
    } else {
        None
    };
    launcher_text_needs_refresh(&raw, &exe, marker)
}

/// Returns `true` when the installed Daemon OS login service launcher is stale and should be
/// transparently rewritten on start/restart/upgrade.
pub fn daemon_os_service_needs_refresh(sock_path: &Path) -> bool {
    let Some(raw) = installed_daemon_launcher_text(sock_path) else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let marker = if cfg!(target_os = "windows") {
        Some("anix-service-v2")
    } else {
        None
    };
    launcher_text_needs_refresh(&raw, &exe, marker)
}

/// Resolve effective `WebServiceSpec` for `start` / `restart` / `--service`, preserving saved
/// `web-service.json`, migrated legacy OS launcher flags, or currently running `web.json` unless
/// explicitly overridden on the CLI.
pub fn resolve_effective_web_spec(
    sock_path: &Path,
    explicit_bind: Option<std::net::SocketAddr>,
    explicit_no_auth: bool,
    explicit_dev_ui: Option<PathBuf>,
) -> WebServiceSpec {
    let from_live = || {
        read_live_web_state(sock_path).map(|st| {
            let is_loopback = st
                .bind
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| a.ip().is_loopback());
            WebServiceConfig {
                bind: st.bind,
                no_auth: !st.auth_enabled && !is_loopback,
                dev_ui: None,
            }
        })
    };
    let from_launcher = || {
        let tokens = tokenize_launcher_args(&installed_web_launcher_text(sock_path)?);
        let mut cfg = WebServiceConfig::default();
        let mut found = false;
        for i in 0..tokens.len() {
            match tokens[i].as_str() {
                "--bind" if i + 1 < tokens.len() => {
                    cfg.bind = tokens[i + 1].clone();
                    found = true;
                }
                "--no-auth" => {
                    cfg.no_auth = true;
                    found = true;
                }
                "--dev-ui" if i + 1 < tokens.len() => {
                    cfg.dev_ui = Some(PathBuf::from(&tokens[i + 1]));
                    found = true;
                }
                _ => {}
            }
        }
        found.then_some(cfg)
    };
    let base = if web_service_info().installed {
        read_web_service_config(sock_path)
            .or_else(from_launcher)
            .or_else(from_live)
            .unwrap_or_default()
    } else {
        from_live()
            .or_else(|| read_web_service_config(sock_path))
            .unwrap_or_default()
    };

    let bind = explicit_bind
        .or_else(|| base.bind.parse::<std::net::SocketAddr>().ok())
        .unwrap_or_else(|| "127.0.0.1:3777".parse().expect("valid default bind"));
    let no_auth = explicit_no_auth || base.no_auth;
    let dev_ui = explicit_dev_ui.or(base.dev_ui);
    WebServiceSpec {
        bind,
        sock_path: sock_path.to_path_buf(),
        no_auth,
        dev_ui,
    }
}

/// Resolve effective daemon working directory for `start` / `restart` / `--service`, preserving
/// saved `daemon-service.json` or migrated legacy OS launcher `--cwd` / `WorkingDirectory`.
pub fn resolve_effective_daemon_cwd(
    sock_path: &Path,
    explicit_cwd: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = explicit_cwd {
        return Some(dir.to_path_buf());
    }
    read_daemon_service_config(sock_path)
        .and_then(|c| c.cwd)
        .or_else(|| {
            let tokens = tokenize_launcher_args(&installed_daemon_launcher_text(sock_path)?);
            (0..tokens.len()).find_map(|i| {
                (tokens[i] == "--cwd").then(|| tokens.get(i + 1).map(PathBuf::from))?
            })
        })
}

fn read_log_tail(path: &Path, max_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(4096);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let take_from = lines.len().saturating_sub(max_lines);
    Some(
        lines[take_from..]
            .iter()
            .map(|l| format!("  | {l}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub fn web_state_path(sock_path: &Path) -> PathBuf {
    sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("web.json")
}

pub fn web_log_path(sock_path: &Path) -> PathBuf {
    sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir)
        .join("web.log")
}

/// Record live `web.json` metadata while preserving any still-live sibling `anix-agent web`
/// listeners attached to the same host socket. Returns live siblings bound to the same TCP port.
pub fn write_web_runtime_state(sock_path: &Path, state: &WebRuntimeState) -> Vec<WebSiblingRecord> {
    let path = web_state_path(sock_path);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut merged = state.clone();
    let mut seen = std::collections::HashSet::new();
    seen.insert(merged.pid);
    merged
        .siblings
        .retain(|s| s.pid > 0 && pid_is_alive(s.pid) && seen.insert(s.pid));
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(prev) = serde_json::from_str::<WebRuntimeState>(&raw)
    {
        if prev.pid > 0 && pid_is_alive(prev.pid) && seen.insert(prev.pid) {
            merged.siblings.push(WebSiblingRecord {
                pid: prev.pid,
                bind: prev.bind,
                auth_enabled: Some(prev.auth_enabled),
            });
        }
        for sib in prev.siblings {
            if sib.pid > 0 && pid_is_alive(sib.pid) && seen.insert(sib.pid) {
                merged.siblings.push(sib);
            }
        }
    }
    if let Ok(json) = serde_json::to_string_pretty(&merged) {
        let _ = fs::write(&path, json);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
    let cur_port = state
        .bind
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|a| a.port());
    merged
        .siblings
        .into_iter()
        .filter(|sib| {
            cur_port.is_some()
                && sib
                    .bind
                    .parse::<std::net::SocketAddr>()
                    .ok()
                    .map(|a| a.port())
                    == cur_port
        })
        .collect()
}

pub fn clear_web_runtime_state_if_owned(sock_path: &Path) {
    let path = web_state_path(sock_path);
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(mut st) = serde_json::from_str::<WebRuntimeState>(&raw)
    {
        let my_pid = std::process::id();
        if st.pid == my_pid {
            st.siblings
                .retain(|s| s.pid > 0 && s.pid != my_pid && pid_is_alive(s.pid));
            if let Some(promoted) = st.siblings.pop() {
                let auth_enabled = promoted.auth_enabled.unwrap_or_else(|| {
                    promoted
                        .bind
                        .parse::<std::net::SocketAddr>()
                        .is_ok_and(|a| !a.ip().is_loopback())
                });
                let next = WebRuntimeState {
                    pid: promoted.pid,
                    url: format!("http://{}/", promoted.bind),
                    bind: promoted.bind,
                    auth_enabled,
                    socket: st.socket,
                    siblings: st.siblings,
                };
                if let Ok(json) = serde_json::to_string_pretty(&next) {
                    let _ = fs::write(&path, json);
                }
            } else {
                let _ = fs::remove_file(&path);
            }
        } else if st.siblings.iter().any(|s| s.pid == my_pid) {
            st.siblings
                .retain(|s| s.pid > 0 && s.pid != my_pid && pid_is_alive(s.pid));
            if let Ok(json) = serde_json::to_string_pretty(&st) {
                let _ = fs::write(&path, json);
            }
        }
    }
}

pub fn read_live_web_state(sock_path: &Path) -> Option<WebRuntimeState> {
    let raw = fs::read_to_string(web_state_path(sock_path)).ok()?;
    let mut st: WebRuntimeState = serde_json::from_str(&raw).ok()?;
    st.siblings
        .retain(|s| s.pid > 0 && s.pid != st.pid && pid_is_alive(s.pid));
    if st.pid > 0 && pid_is_alive(st.pid) {
        Some(st)
    } else if let Some(promoted) = st.siblings.pop() {
        let auth_enabled = promoted.auth_enabled.unwrap_or_else(|| {
            promoted
                .bind
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| !a.ip().is_loopback())
        });
        Some(WebRuntimeState {
            pid: promoted.pid,
            url: format!("http://{}/", promoted.bind),
            bind: promoted.bind,
            auth_enabled,
            socket: st.socket,
            siblings: st.siblings,
        })
    } else {
        None
    }
}

/// Inspect whether `anix-agent web` is currently registered as a user-level OS service.
pub fn web_service_info() -> ServiceInfo {
    os_service_info_for(&WEB_TARGET)
}

pub fn wait_for_web_ready(sock_path: &Path, timeout: Duration) -> Result<WebRuntimeState, String> {
    wait_for_web_ready_excluding(sock_path, timeout, &[])
}

pub fn wait_for_web_ready_excluding(
    sock_path: &Path,
    timeout: Duration,
    exclude_pids: &[u32],
) -> Result<WebRuntimeState, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(st) = read_live_web_state(sock_path)
            && !exclude_pids.contains(&st.pid)
        {
            return Ok(st);
        }
        thread::sleep(Duration::from_millis(40));
    }
    let log = web_log_path(sock_path);
    if let Some(tail) = read_log_tail(&log, 8) {
        Err(format!(
            "timed out waiting for `anix-agent web` to start (see `{}`):\n{tail}",
            log.display()
        ))
    } else {
        Err(format!(
            "timed out waiting for `anix-agent web` to start (see `{}`)",
            log.display()
        ))
    }
}

/// Spawn `anix-agent web` detached in the background and wait for it to bind.
pub fn spawn_detached_web(spec: &WebServiceSpec) -> Result<WebRuntimeState, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate `anix-agent` executable: {e}"))?;
    let log_path = web_log_path(&spec.sock_path);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create state dir `{}`: {e}", parent.display()))?;
    }

    let mut cmd = Command::new(exe);
    cmd.args(spec.cli_args());

    let log_io = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);
    let log_err = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);

    cmd.stdin(Stdio::null()).stdout(log_io).stderr(log_err);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches `web` into its own session.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        clear_std_handle_inheritance();
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn()
        .map_err(|e| format!("failed spawning background `anix-agent web`: {e}"))?;

    wait_for_web_ready(&spec.sock_path, Duration::from_secs(8))
}

/// Start the `web` OS service if installed (auto-healing stale legacy launchers), otherwise spawn detached.
pub fn start_web(spec: &WebServiceSpec) -> Result<(&'static str, WebRuntimeState), String> {
    if let Some(st) = read_live_web_state(&spec.sock_path) {
        return Ok(("already running", st));
    }
    let info = web_service_info();
    if info.installed {
        let is_system_unit = info.backend == "systemd (system)";
        if !is_system_unit {
            write_web_service_config(&spec.sock_path, &spec.to_service_config())?;
            if web_os_service_needs_refresh(&spec.sock_path) {
                let (svc, st) = install_web_os_service(spec)?;
                return Ok((svc.backend, st));
            }
        }
        os_web_service_start()?;
        let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(6))?;
        return Ok((info.backend, st));
    }
    let st = spawn_detached_web(spec)?;
    Ok(("detached", st))
}

/// Gracefully stop `anix-agent web` (OS service if installed, primary PID, and any tracked
/// same-socket sibling `anix-agent web` listeners). Never stops `anix-agent daemon`.
pub fn stop_web(sock_path: &Path) -> Result<Option<u32>, String> {
    let prev = read_live_web_state(sock_path);
    let prev_pid = prev.as_ref().map(|s| s.pid);
    let mut pids: Vec<u32> = Vec::new();
    if let Some(st) = prev {
        pids.push(st.pid);
        for sib in st.siblings {
            if !pids.contains(&sib.pid) {
                pids.push(sib.pid);
            }
        }
    }
    if web_service_info().installed {
        os_web_service_stop()?;
    }
    if !pids.is_empty() {
        for &pid in &pids {
            if pid_is_alive(pid) {
                signal_pid(pid, StopSignal::Terminate);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && pids.iter().any(|&p| pid_is_alive(p)) {
            thread::sleep(Duration::from_millis(30));
        }
        for &pid in &pids {
            if pid_is_alive(pid) {
                #[cfg(unix)]
                // SAFETY: `libc::kill` with `SIGKILL` is safe for an owned deadlocked PID.
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
                #[cfg(not(unix))]
                signal_pid(pid, StopSignal::Terminate);
            }
        }
        let _ = fs::remove_file(web_state_path(sock_path));
    }
    Ok(prev_pid)
}

/// Restart (or upgrade) `anix-agent web` without disturbing `anix-agent daemon`.
///
/// When an OS login service is installed, this persists `web-service.json` and automatically
/// refreshes stale legacy launchers (e.g. pre-`--service` scripts with removed `--proxy-only`,
/// moved binary paths, or missing Windows log redirection) so upgrades never require a manual
/// `anix-agent web install`.
pub fn restart_web(
    spec: &WebServiceSpec,
    refresh_service: bool,
) -> Result<(&'static str, WebRuntimeState), String> {
    let prev_pids: Vec<u32> = read_live_web_state(&spec.sock_path)
        .map(|s| {
            std::iter::once(s.pid)
                .chain(s.siblings.into_iter().map(|b| b.pid))
                .collect()
        })
        .unwrap_or_default();
    let info = web_service_info();
    if info.installed {
        let is_system_unit = info.backend == "systemd (system)";
        if is_system_unit {
            os_web_service_restart()?;
            let st =
                wait_for_web_ready_excluding(&spec.sock_path, Duration::from_secs(6), &prev_pids)?;
            return Ok((info.backend, st));
        }
        write_web_service_config(&spec.sock_path, &spec.to_service_config())?;
        let user_svc_res = if refresh_service || web_os_service_needs_refresh(&spec.sock_path) {
            install_web_os_service(spec).map(|(svc, st)| (svc.backend, st))
        } else if info.backend == "systemd --user" {
            // Atomic `systemctl --user restart` avoids cgroup self-termination during self-upgrade.
            os_web_service_restart().and_then(|()| {
                wait_for_web_ready_excluding(&spec.sock_path, Duration::from_secs(6), &prev_pids)
                    .map(|st| (info.backend, st))
            })
        } else {
            let _ = stop_web(&spec.sock_path);
            os_web_service_start().and_then(|()| {
                wait_for_web_ready_excluding(&spec.sock_path, Duration::from_secs(6), &prev_pids)
                    .map(|st| (info.backend, st))
            })
        };
        match user_svc_res {
            Ok(pair) => return Ok(pair),
            Err(err) if info.backend == "systemd --user" && is_systemd_user_bus_error(&err) => {
                eprintln!("warning: {err}; falling back to detached `anix-agent web`");
                let _ = stop_web(&spec.sock_path);
                let st = spawn_detached_web(spec)?;
                return Ok(("detached (no user D-Bus)", st));
            }
            Err(err) => return Err(err),
        }
    }
    let _ = stop_web(&spec.sock_path);
    let st = spawn_detached_web(spec)?;
    Ok(("detached", st))
}

/// Install and immediately start `anix-agent web` as a user-level OS login service (no sudo).
pub fn install_web_os_service(
    spec: &WebServiceSpec,
) -> Result<(ServiceInfo, WebRuntimeState), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate `anix-agent` executable: {e}"))?;
    let log_path = web_log_path(&spec.sock_path);
    let state_dir = spec
        .sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&state_dir)
        .map_err(|e| format!("cannot create state dir `{}`: {e}", state_dir.display()))?;
    write_web_service_config(&spec.sock_path, &spec.to_service_config())?;
    let _ = stop_web(&spec.sock_path);
    #[cfg(target_os = "windows")]
    let _ = start_daemon(&spec.sock_path);

    let cli_args = spec.service_cli_args();
    install_os_service_unit(
        &WEB_TARGET,
        &exe,
        &cli_args,
        None,
        &log_path,
        &state_dir,
        true,
    )?;
    let wait_secs = if cfg!(target_os = "windows") { 12 } else { 6 };
    let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(wait_secs))?;
    Ok((web_service_info(), st))
}

/// Stop and uninstall the `anix-agent web` user-level OS login service.
pub fn uninstall_web_os_service(sock_path: &Path) -> Result<bool, String> {
    if !web_service_info().installed {
        return Ok(false);
    }
    let _ = stop_web(sock_path);
    let removed = uninstall_os_service_unit(&WEB_TARGET, sock_path.parent())?;
    if removed {
        let _ = fs::remove_file(web_state_path(sock_path));
        let _ = fs::remove_file(web_service_config_path(sock_path));
    }
    Ok(removed)
}

fn os_web_service_start() -> Result<(), String> {
    os_service_start_for(&WEB_TARGET)
}

fn os_web_service_stop() -> Result<(), String> {
    os_service_stop_for(&WEB_TARGET)
}

fn os_web_service_restart() -> Result<(), String> {
    os_service_restart_for(&WEB_TARGET)
}

#[allow(dead_code)]
fn render_macos_web_plist(
    exe: &Path,
    cli_args: &[String],
    log_path: &Path,
    path_env: &str,
) -> String {
    render_macos_plist_for(&WEB_TARGET, exe, cli_args, None, log_path, path_env)
}

#[allow(dead_code)]
fn render_linux_web_systemd_unit(exe: &Path, cli_args: &[String], path_env: &str) -> String {
    render_linux_systemd_unit_for(&WEB_TARGET, exe, cli_args, None, path_env, true)
}

/// Convenience helper for checking whether `io::Error` indicates daemon is offline.
#[allow(dead_code)]
pub fn is_not_running_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(target_os = "windows")]
fn schtask_exists(name: &str) -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "windows")]
fn windows_startup_vbs_path(name: &str) -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join(format!("{name}.vbs")),
    )
}

#[cfg(target_os = "windows")]
fn launch_windows_vbs(vbs_path: &Path) -> Result<(), String> {
    Command::new("wscript.exe")
        .args(["//B", "//NoLogo"])
        .arg(vbs_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| {
            format!(
                "failed launching `{}` via wscript.exe: {e}",
                vbs_path.display()
            )
        })
}

fn windows_vbs_escape(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// Generate a hidden Windows Script Host launcher (`.vbs`) so Task Scheduler runs `anix-agent.exe`
/// directly (without `cmd.exe`, avoiding `%VAR%` environment expansion in paths) with window style
/// `0` (`SW_HIDE`) and a sane working directory instead of `C:\WINDOWS\system32`.
///
/// Log redirection to `web.log` / `daemon.log` is handled inside the `--service` process itself
/// via [`redirect_service_stdio_to_log`]. Always write with [`encode_utf16le_with_bom`] so
/// non-ASCII usernames/paths decode reliably regardless of Windows ANSI code page.
pub fn build_windows_hidden_launcher_vbs(
    exe: &Path,
    args: &[String],
    work_dir: &Path,
    log_path: Option<&Path>,
) -> String {
    let _ = log_path;
    let mut cmdline = format!("\"{}\"", exe.display());
    for arg in args {
        cmdline.push(' ');
        cmdline.push('"');
        cmdline.push_str(arg);
        cmdline.push('"');
    }
    format!(
        "' anix-service-v2\r\n\
         Set shell = CreateObject(\"WScript.Shell\")\r\n\
         shell.CurrentDirectory = \"{}\"\r\n\
         shell.Run \"{}\", 0, False\r\n",
        windows_vbs_escape(&work_dir.display().to_string()),
        windows_vbs_escape(&cmdline),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_macos_plist_and_linux_systemd_unit() {
        let plist = render_macos_plist(
            Path::new("/Users/me/.local/bin/anix-agent"),
            Path::new("/Users/me/.local/state/anix-agent/host.sock"),
            Some(Path::new("/Users/me/works")),
            Path::new("/Users/me/.local/state/anix-agent/daemon.log"),
            "/opt/homebrew/bin:/usr/bin:/bin",
        );
        assert!(plist.contains("<string>dev.anix.agent</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(plist.contains("/Users/me/.local/bin/anix-agent"));
        assert!(plist.contains("<string>--service</string>"));
        assert!(
            plist.contains("<key>WorkingDirectory</key>\n    <string>/Users/me/works</string>")
        );

        let unit = render_linux_systemd_unit(
            Path::new("/home/me/.local/bin/anix-agent"),
            Path::new("/home/me/.local/state/anix-agent/host.sock"),
            Some(Path::new("/home/me/works")),
            "/usr/local/bin:/usr/bin",
        );
        assert!(unit.contains(
            "ExecStart=\"/home/me/.local/bin/anix-agent\" daemon --service --socket \"/home/me/.local/state/anix-agent/host.sock\""
        ));
        assert!(unit.contains("WorkingDirectory=/home/me/works"));
        assert!(unit.contains("Restart=on-failure"));

        let web_spec = WebServiceSpec {
            bind: "0.0.0.0:3777".parse().unwrap(),
            sock_path: PathBuf::from("/Users/me/.local/state/anix-agent/host.sock"),
            no_auth: false,
            dev_ui: None,
        };
        let web_plist = render_macos_web_plist(
            Path::new("/Users/me/.local/bin/anix-agent"),
            &web_spec.service_cli_args(),
            Path::new("/Users/me/.local/state/anix-agent/web.log"),
            "/opt/homebrew/bin:/usr/bin:/bin",
        );
        assert!(web_plist.contains("<string>dev.anix.agent.web</string>"));
        assert!(web_plist.contains("<string>--service</string>"));
        assert!(!web_plist.contains("--proxy-only"));
        assert!(!web_plist.contains("--token"));

        let web_unit = render_linux_web_systemd_unit(
            Path::new("/home/me/.local/bin/anix-agent"),
            &web_spec.service_cli_args(),
            "/usr/local/bin:/usr/bin",
        );
        assert!(web_unit.contains("After=network-online.target anix-agent.service"));
        assert!(web_unit.contains("\"--service\""));
        assert!(!web_unit.contains("--proxy-only"));

        let win_vbs = build_windows_hidden_launcher_vbs(
            Path::new(r"C:\Users\lenovo\.local\bin\anix-agent.exe"),
            &web_spec.service_cli_args(),
            Path::new(r"C:\Users\lenovo"),
            None,
        );
        assert!(win_vbs.contains("anix-service-v2"));
        assert!(win_vbs.contains("CreateObject(\"WScript.Shell\")"));
        assert!(win_vbs.contains("shell.CurrentDirectory = \"C:\\Users\\lenovo\""));
        assert!(!win_vbs.contains("cmd.exe"));
        assert!(win_vbs.contains("\"\"--service\"\""));
        assert!(win_vbs.contains(", 0, False"));
        assert!(!win_vbs.contains("--proxy-only"));

        let utf16 = encode_utf16le_with_bom(&win_vbs);
        assert!(utf16.starts_with(&[0xFF, 0xFE]));
        let tmp = std::env::temp_dir().join("anix-test-vbs-utf16.vbs");
        let chinese_vbs = build_windows_hidden_launcher_vbs(
            Path::new(r"C:\Users\中文用户\anix-agent.exe"),
            &web_spec.service_cli_args(),
            Path::new(r"C:\Users\中文用户\works"),
            None,
        );
        fs::write(&tmp, encode_utf16le_with_bom(&chinese_vbs)).unwrap();
        let decoded = read_text_auto_encoding(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        assert_eq!(decoded, chinese_vbs);
        assert_eq!(
            parse_launcher_socket(&win_vbs),
            Some(web_spec.sock_path.clone())
        );
    }

    #[test]
    fn detects_stale_launchers_and_parses_socket() {
        let exe = Path::new(r"C:\Users\lenovo\.local\bin\anix-agent.exe");
        let fresh_spec = WebServiceSpec {
            bind: "0.0.0.0:3777".parse().unwrap(),
            sock_path: PathBuf::from(r"C:\Users\lenovo\state\host.sock"),
            no_auth: true,
            dev_ui: None,
        };
        let fresh_vbs = build_windows_hidden_launcher_vbs(
            exe,
            &fresh_spec.service_cli_args(),
            Path::new(r"C:\Users\lenovo"),
            None,
        );
        assert!(!launcher_text_needs_refresh(
            &fresh_vbs,
            exe,
            Some("anix-service-v2")
        ));
        assert_eq!(
            parse_launcher_socket(&fresh_vbs),
            Some(PathBuf::from(r"C:\Users\lenovo\state\host.sock"))
        );
        assert!(launcher_text_needs_refresh(
            "ExecStart=/usr/bin/anix-agent web --bind 0.0.0.0:3777",
            Path::new("/usr/bin/anix-agent"),
            None
        ));
        assert!(is_systemd_user_bus_error(
            "`systemctl --user start anix-agent-web.service` failed: Failed to get D-Bus connection"
        ));
        assert!(is_systemd_user_bus_error(
            "Failed to connect to bus: No medium found"
        ));
        assert!(!is_systemd_user_bus_error("Unit not found"));
    }
}
