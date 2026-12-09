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

#[cfg(target_os = "macos")]
const LAUNCHD_LABEL: &str = "dev.anix.agent";
#[cfg(target_os = "macos")]
const LAUNCHD_WEB_LABEL: &str = "dev.anix.agent.web";

#[cfg(target_os = "linux")]
const SYSTEMD_UNIT: &str = "anix-agent.service";
#[cfg(target_os = "linux")]
const SYSTEMD_WEB_UNIT: &str = "anix-agent-web.service";

#[cfg(target_os = "windows")]
const WINDOWS_TASK: &str = "AnixAgentDaemon";
#[cfg(target_os = "windows")]
const WINDOWS_WEB_TASK: &str = "AnixAgentWeb";

/// Summary of OS login-service registration state.
#[derive(Debug, Clone)]
pub struct ServiceInfo {
    pub installed: bool,
    pub backend: &'static str,
    pub path: Option<PathBuf>,
}

/// Inspect whether `anix-agent daemon` is currently registered as a user-level OS service.
pub fn service_info() -> ServiceInfo {
    #[cfg(target_os = "macos")]
    {
        let p = macos_plist_path();
        let installed = p.as_ref().is_some_and(|path| path.is_file());
        ServiceInfo {
            installed,
            backend: "launchd",
            path: p,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let p = linux_unit_path();
        let installed = p.as_ref().is_some_and(|path| path.is_file());
        ServiceInfo {
            installed,
            backend: "systemd --user",
            path: p,
        }
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_TASK) {
            return ServiceInfo {
                installed: true,
                backend: "Task Scheduler",
                path: None,
            };
        }
        let startup = windows_startup_vbs_path(WINDOWS_TASK);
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
        ServiceInfo {
            installed: false,
            backend: "unsupported",
            path: None,
        }
    }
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
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate `anix-agent` executable: {e}"))?;
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create state dir `{}`: {e}", parent.display()))?;
    }

    let mut cmd = Command::new(exe);
    cmd.arg("daemon").arg("--socket").arg(sock_path);
    if let Ok(cwd) = std::env::current_dir() {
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
    Err(format!(
        "timed out waiting for `anix-agent daemon` socket at `{}`",
        sock_path.display()
    ))
}

/// Start the OS service if installed (otherwise spawn detached).
pub fn start_daemon(sock_path: &Path) -> Result<&'static str, String> {
    if HostClient::try_connect(sock_path).is_some() {
        return Ok("already running");
    }
    let info = service_info();
    if info.installed {
        os_service_start()?;
        wait_for_socket_ready(sock_path, Duration::from_secs(6))?;
        return Ok(info.backend);
    }
    spawn_detached_daemon(sock_path)?;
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

/// Install and start the user-level OS login service pointing to the current `anix-agent` binary.
pub fn install_os_service(sock_path: &Path) -> Result<ServiceInfo, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate `anix-agent` executable: {e}"))?;
    let state_dir = sock_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&state_dir)
        .map_err(|e| format!("cannot create state dir `{}`: {e}", state_dir.display()))?;

    #[cfg(target_os = "macos")]
    {
        let plist_path = macos_plist_path()
            .ok_or_else(|| "cannot resolve `$HOME/Library/LaunchAgents`".to_owned())?;
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        let log_path = state_dir.join("daemon.log");
        let path_env = std::env::var("PATH")
            .unwrap_or_else(|_| "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".into());
        let plist = render_macos_plist(&exe, sock_path, &log_path, &path_env);
        fs::write(&plist_path, plist)
            .map_err(|e| format!("failed writing `{}`: {e}", plist_path.display()))?;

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
        wait_for_socket_ready(sock_path, Duration::from_secs(6))?;
        Ok(service_info())
    }

    #[cfg(target_os = "linux")]
    {
        let unit_path = linux_unit_path()
            .ok_or_else(|| "cannot resolve `~/.config/systemd/user`".to_owned())?;
        if let Some(parent) = unit_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        let path_env =
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
        let unit = render_linux_systemd_unit(&exe, sock_path, &path_env);
        fs::write(&unit_path, unit)
            .map_err(|e| format!("failed writing `{}`: {e}", unit_path.display()))?;

        run_cmd("systemctl", &["--user", "daemon-reload"])?;
        run_cmd("systemctl", &["--user", "enable", "--now", SYSTEMD_UNIT])?;
        wait_for_socket_ready(sock_path, Duration::from_secs(6))?;
        Ok(service_info())
    }

    #[cfg(target_os = "windows")]
    {
        let home_dir =
            workbench_core::platform::discover_home_dir().unwrap_or_else(|| state_dir.clone());
        let args = vec![
            "daemon".to_owned(),
            "--socket".to_owned(),
            sock_path.display().to_string(),
            "--cwd".to_owned(),
            home_dir.display().to_string(),
        ];
        let vbs_path = state_dir.join("launch-daemon.vbs");
        let vbs = build_windows_hidden_launcher_vbs(&exe, &args, &home_dir);
        fs::write(&vbs_path, &vbs)
            .map_err(|e| format!("failed writing `{}`: {e}", vbs_path.display()))?;
        let tr = format!("wscript.exe //B //NoLogo \"{}\"", vbs_path.display());
        if run_cmd(
            "schtasks",
            &[
                "/Create",
                "/SC",
                "ONLOGON",
                "/TN",
                WINDOWS_TASK,
                "/TR",
                &tr,
                "/F",
            ],
        )
        .is_ok()
        {
            if let Some(startup) = windows_startup_vbs_path(WINDOWS_TASK) {
                let _ = fs::remove_file(startup);
            }
            let _ = run_cmd("schtasks", &["/Run", "/TN", WINDOWS_TASK]);
        } else {
            // Standard (non-admin) Windows users cannot create `/SC ONLOGON` scheduled tasks;
            // fall back cleanly to the per-user Startup folder (no administrator rights needed).
            let startup = windows_startup_vbs_path(WINDOWS_TASK)
                .ok_or_else(|| "cannot resolve Windows Startup folder (`%APPDATA%`)".to_owned())?;
            if let Some(parent) = startup.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
            }
            fs::write(&startup, &vbs)
                .map_err(|e| format!("failed writing `{}`: {e}", startup.display()))?;
            launch_windows_vbs(&startup)?;
        }
        wait_for_socket_ready(sock_path, Duration::from_secs(12))?;
        Ok(service_info())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (exe, state_dir);
        Err("OS login service installation is not supported on this platform".into())
    }
}

/// Stop and uninstall the user-level OS login service.
pub fn uninstall_os_service() -> Result<bool, String> {
    let info = service_info();
    if !info.installed {
        return Ok(false);
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(plist_path) = macos_plist_path() {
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
        let _ = run_cmd("systemctl", &["--user", "disable", "--now", SYSTEMD_UNIT]);
        if let Some(unit_path) = linux_unit_path() {
            let _ = fs::remove_file(unit_path);
        }
        let _ = run_cmd("systemctl", &["--user", "daemon-reload"]);
        Ok(true)
    }

    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_TASK) {
            let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_TASK]);
            let _ = run_cmd("schtasks", &["/Delete", "/TN", WINDOWS_TASK, "/F"]);
        }
        if let Some(startup) = windows_startup_vbs_path(WINDOWS_TASK) {
            let _ = fs::remove_file(startup);
        }
        if let Some(dir) = HostClient::default_socket_path().parent() {
            let _ = fs::remove_file(dir.join("launch-daemon.vbs"));
        }
        Ok(true)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(false)
    }
}

fn os_service_start() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let plist_path =
            macos_plist_path().ok_or_else(|| "cannot resolve LaunchAgents path".to_owned())?;
        let domain = macos_gui_domain();
        let target = format!("{domain}/{LAUNCHD_LABEL}");
        let kick = Command::new("launchctl")
            .args(["kickstart", &target])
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
        run_cmd("systemctl", &["--user", "start", SYSTEMD_UNIT])
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_TASK) {
            run_cmd("schtasks", &["/Run", "/TN", WINDOWS_TASK])
        } else if let Some(startup) = windows_startup_vbs_path(WINDOWS_TASK).filter(|p| p.is_file())
        {
            launch_windows_vbs(&startup)
        } else {
            Err("Windows daemon login service is not installed".into())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("OS service unsupported on this platform".into())
    }
}

fn os_service_stop() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Some(plist_path) = macos_plist_path() {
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
        run_cmd("systemctl", &["--user", "stop", SYSTEMD_UNIT])
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_TASK) {
            let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_TASK]);
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(())
    }
}

fn os_service_restart() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let domain = macos_gui_domain();
        let target = format!("{domain}/{LAUNCHD_LABEL}");
        let kick = Command::new("launchctl")
            .args(["kickstart", "-k", &target])
            .output()
            .map_err(|e| format!("failed running `launchctl kickstart -k`: {e}"))?;
        if kick.status.success() {
            return Ok(());
        }
        os_service_stop()?;
        os_service_start()
    }
    #[cfg(target_os = "linux")]
    {
        run_cmd("systemctl", &["--user", "restart", SYSTEMD_UNIT])
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_TASK) {
            let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_TASK]);
            run_cmd("schtasks", &["/Run", "/TN", WINDOWS_TASK])
        } else if let Some(startup) = windows_startup_vbs_path(WINDOWS_TASK).filter(|p| p.is_file())
        {
            launch_windows_vbs(&startup)
        } else {
            Err("Windows daemon login service is not installed".into())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("OS service unsupported on this platform".into())
    }
}

#[allow(dead_code)]
fn run_cmd(program: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(program)
        .args(args)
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
fn macos_plist_path() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| {
        PathBuf::from(h)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"))
    })
}

#[cfg(target_os = "linux")]
fn linux_unit_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("systemd").join("user").join(SYSTEMD_UNIT))
}

#[allow(dead_code)]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[allow(dead_code)]
fn render_macos_plist(exe: &Path, sock_path: &Path, log_path: &Path, path_env: &str) -> String {
    let exe_s = xml_escape(&exe.display().to_string());
    let sock_s = xml_escape(&sock_path.display().to_string());
    let log_s = xml_escape(&log_path.display().to_string());
    let path_s = xml_escape(path_env);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.anix.agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_s}</string>
        <string>daemon</string>
        <string>--socket</string>
        <string>{sock_s}</string>
    </array>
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
fn render_linux_systemd_unit(exe: &Path, sock_path: &Path, path_env: &str) -> String {
    format!(
        r#"[Unit]
Description=Anix Agent Unified Daemon (Workbench + Embedded Hive Mesh)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart="{}" daemon --socket "{}"
Restart=on-failure
RestartSec=2
Environment="PATH={}"

[Install]
WantedBy=default.target
"#,
        exe.display(),
        sock_path.display(),
        path_env
    )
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
}

/// Configuration baked into the `anix-agent web` OS service or detached background launch.
#[derive(Debug, Clone)]
pub struct WebServiceSpec {
    pub bind: std::net::SocketAddr,
    pub sock_path: PathBuf,
    pub no_auth: bool,
    pub dev_ui: Option<PathBuf>,
}

impl WebServiceSpec {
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

pub fn write_web_runtime_state(sock_path: &Path, state: &WebRuntimeState) {
    let path = web_state_path(sock_path);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(state) {
        let _ = fs::write(&path, json);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

pub fn clear_web_runtime_state_if_owned(sock_path: &Path) {
    let path = web_state_path(sock_path);
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(st) = serde_json::from_str::<WebRuntimeState>(&raw)
        && st.pid == std::process::id()
    {
        let _ = fs::remove_file(&path);
    }
}

pub fn read_live_web_state(sock_path: &Path) -> Option<WebRuntimeState> {
    let raw = fs::read_to_string(web_state_path(sock_path)).ok()?;
    let st: WebRuntimeState = serde_json::from_str(&raw).ok()?;
    if st.pid > 0 && pid_is_alive(st.pid) {
        Some(st)
    } else {
        None
    }
}

/// Inspect whether `anix-agent web` is currently registered as a user-level OS service.
pub fn web_service_info() -> ServiceInfo {
    #[cfg(target_os = "macos")]
    {
        let p = macos_web_plist_path();
        let installed = p.as_ref().is_some_and(|path| path.is_file());
        ServiceInfo {
            installed,
            backend: "launchd",
            path: p,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let p = linux_web_unit_path();
        let installed = p.as_ref().is_some_and(|path| path.is_file());
        ServiceInfo {
            installed,
            backend: "systemd --user",
            path: p,
        }
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_WEB_TASK) {
            return ServiceInfo {
                installed: true,
                backend: "Task Scheduler",
                path: None,
            };
        }
        let startup = windows_startup_vbs_path(WINDOWS_WEB_TASK);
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
        ServiceInfo {
            installed: false,
            backend: "unsupported",
            path: None,
        }
    }
}

pub fn wait_for_web_ready(sock_path: &Path, timeout: Duration) -> Result<WebRuntimeState, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(st) = read_live_web_state(sock_path) {
            return Ok(st);
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err(format!(
        "timed out waiting for `anix-agent web` to start (see `{}`)",
        web_log_path(sock_path).display()
    ))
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

/// Start the `web` OS service if installed (otherwise spawn detached).
pub fn start_web(spec: &WebServiceSpec) -> Result<(&'static str, WebRuntimeState), String> {
    if let Some(st) = read_live_web_state(&spec.sock_path) {
        return Ok(("already running", st));
    }
    let info = web_service_info();
    if info.installed {
        os_web_service_start()?;
        let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(6))?;
        return Ok((info.backend, st));
    }
    let st = spawn_detached_web(spec)?;
    Ok(("detached", st))
}

/// Gracefully stop `anix-agent web` (both OS service if installed and any detached PID).
/// Never stops `anix-agent daemon`.
pub fn stop_web(sock_path: &Path) -> Result<Option<u32>, String> {
    let prev_pid = read_live_web_state(sock_path).map(|s| s.pid);
    if web_service_info().installed {
        os_web_service_stop()?;
    }
    if let Some(pid) = prev_pid {
        if pid_is_alive(pid) {
            signal_pid(pid, StopSignal::Terminate);
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && pid_is_alive(pid) {
            thread::sleep(Duration::from_millis(30));
        }
        if pid_is_alive(pid) {
            #[cfg(unix)]
            // SAFETY: `libc::kill` with `SIGKILL` is safe for an owned deadlocked PID.
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
            #[cfg(not(unix))]
            signal_pid(pid, StopSignal::Terminate);
        }
        let _ = fs::remove_file(web_state_path(sock_path));
    }
    Ok(prev_pid)
}

/// Restart (or upgrade) `anix-agent web` without disturbing `anix-agent daemon`.
pub fn restart_web(spec: &WebServiceSpec) -> Result<(&'static str, WebRuntimeState), String> {
    let info = web_service_info();
    if info.installed {
        let _ = stop_web(&spec.sock_path);
        os_web_service_start()?;
        let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(6))?;
        return Ok((info.backend, st));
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
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create state dir `{}`: {e}", parent.display()))?;
    }
    // Stop any previously running detached `web` so port binding never collides.
    let _ = stop_web(&spec.sock_path);

    let cli_args = spec.cli_args();

    #[cfg(target_os = "macos")]
    {
        let plist_path = macos_web_plist_path()
            .ok_or_else(|| "cannot resolve `$HOME/Library/LaunchAgents`".to_owned())?;
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        let path_env = std::env::var("PATH")
            .unwrap_or_else(|_| "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".into());
        let plist = render_macos_web_plist(&exe, &cli_args, &log_path, &path_env);
        fs::write(&plist_path, plist)
            .map_err(|e| format!("failed writing `{}`: {e}", plist_path.display()))?;
        {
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
        let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(6))?;
        Ok((web_service_info(), st))
    }

    #[cfg(target_os = "linux")]
    {
        let unit_path = linux_web_unit_path()
            .ok_or_else(|| "cannot resolve `~/.config/systemd/user`".to_owned())?;
        if let Some(parent) = unit_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        }
        let path_env =
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
        let unit = render_linux_web_systemd_unit(&exe, &cli_args, &path_env);
        fs::write(&unit_path, unit)
            .map_err(|e| format!("failed writing `{}`: {e}", unit_path.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&unit_path, fs::Permissions::from_mode(0o600));
        }

        run_cmd("systemctl", &["--user", "daemon-reload"])?;
        run_cmd(
            "systemctl",
            &["--user", "enable", "--now", SYSTEMD_WEB_UNIT],
        )?;
        let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(6))?;
        Ok((web_service_info(), st))
    }

    #[cfg(target_os = "windows")]
    {
        // Ensure the host daemon is already listening before launching the web gateway
        // so cold `web install` never races daemon startup.
        let _ = start_daemon(&spec.sock_path);
        let state_dir = spec
            .sock_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let home_dir =
            workbench_core::platform::discover_home_dir().unwrap_or_else(|| state_dir.clone());
        let vbs_path = state_dir.join("launch-web.vbs");
        let vbs = build_windows_hidden_launcher_vbs(&exe, &cli_args, &home_dir);
        fs::write(&vbs_path, &vbs)
            .map_err(|e| format!("failed writing `{}`: {e}", vbs_path.display()))?;
        let tr = format!("wscript.exe //B //NoLogo \"{}\"", vbs_path.display());
        if run_cmd(
            "schtasks",
            &[
                "/Create",
                "/SC",
                "ONLOGON",
                "/TN",
                WINDOWS_WEB_TASK,
                "/TR",
                &tr,
                "/F",
            ],
        )
        .is_ok()
        {
            if let Some(startup) = windows_startup_vbs_path(WINDOWS_WEB_TASK) {
                let _ = fs::remove_file(startup);
            }
            let _ = run_cmd("schtasks", &["/Run", "/TN", WINDOWS_WEB_TASK]);
        } else {
            // Standard (non-admin) Windows users cannot create `/SC ONLOGON` scheduled tasks;
            // fall back cleanly to the per-user Startup folder (no administrator rights needed).
            let startup = windows_startup_vbs_path(WINDOWS_WEB_TASK)
                .ok_or_else(|| "cannot resolve Windows Startup folder (`%APPDATA%`)".to_owned())?;
            if let Some(parent) = startup.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
            }
            fs::write(&startup, &vbs)
                .map_err(|e| format!("failed writing `{}`: {e}", startup.display()))?;
            launch_windows_vbs(&startup)?;
        }
        let st = wait_for_web_ready(&spec.sock_path, Duration::from_secs(12))?;
        Ok((web_service_info(), st))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (exe, cli_args);
        Err("OS login service installation is not supported on this platform".into())
    }
}

/// Stop and uninstall the `anix-agent web` user-level OS login service.
pub fn uninstall_web_os_service(sock_path: &Path) -> Result<bool, String> {
    let info = web_service_info();
    if !info.installed {
        return Ok(false);
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(plist_path) = macos_web_plist_path() {
            let domain = macos_gui_domain();
            let _ = Command::new("launchctl")
                .args(["bootout", &domain])
                .arg(&plist_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = fs::remove_file(&plist_path);
        }
        let _ = fs::remove_file(web_state_path(sock_path));
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    {
        let _ = run_cmd(
            "systemctl",
            &["--user", "disable", "--now", SYSTEMD_WEB_UNIT],
        );
        if let Some(unit_path) = linux_web_unit_path() {
            let _ = fs::remove_file(unit_path);
        }
        let _ = run_cmd("systemctl", &["--user", "daemon-reload"]);
        let _ = fs::remove_file(web_state_path(sock_path));
        Ok(true)
    }

    #[cfg(target_os = "windows")]
    {
        // Stop the live `anix-agent.exe web` process FIRST (reading `web.json` before removing it),
        // because `wscript.exe` exits immediately after spawning `anix-agent.exe` so `schtasks /End`
        // alone does not terminate the running WebUI process!
        let _ = stop_web(sock_path);
        if schtask_exists(WINDOWS_WEB_TASK) {
            let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_WEB_TASK]);
            let _ = run_cmd("schtasks", &["/Delete", "/TN", WINDOWS_WEB_TASK, "/F"]);
        }
        if let Some(startup) = windows_startup_vbs_path(WINDOWS_WEB_TASK) {
            let _ = fs::remove_file(startup);
        }
        let _ = fs::remove_file(web_state_path(sock_path));
        if let Some(dir) = sock_path.parent() {
            let _ = fs::remove_file(dir.join("launch-web.vbs"));
        }
        Ok(true)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = sock_path;
        Ok(false)
    }
}

fn os_web_service_start() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let plist_path =
            macos_web_plist_path().ok_or_else(|| "cannot resolve LaunchAgents path".to_owned())?;
        let domain = macos_gui_domain();
        let target = format!("{domain}/{LAUNCHD_WEB_LABEL}");
        let kick = Command::new("launchctl")
            .args(["kickstart", &target])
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
        run_cmd("systemctl", &["--user", "start", SYSTEMD_WEB_UNIT])
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_WEB_TASK) {
            run_cmd("schtasks", &["/Run", "/TN", WINDOWS_WEB_TASK])
        } else if let Some(startup) =
            windows_startup_vbs_path(WINDOWS_WEB_TASK).filter(|p| p.is_file())
        {
            launch_windows_vbs(&startup)
        } else {
            Err("Windows web login service is not installed".into())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("OS service unsupported on this platform".into())
    }
}

fn os_web_service_stop() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Some(plist_path) = macos_web_plist_path() {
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
        run_cmd("systemctl", &["--user", "stop", SYSTEMD_WEB_UNIT])
    }
    #[cfg(target_os = "windows")]
    {
        if schtask_exists(WINDOWS_WEB_TASK) {
            let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_WEB_TASK]);
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn macos_web_plist_path() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| {
        PathBuf::from(h)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCHD_WEB_LABEL}.plist"))
    })
}

#[cfg(target_os = "linux")]
fn linux_web_unit_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("systemd").join("user").join(SYSTEMD_WEB_UNIT))
}

#[allow(dead_code)]
fn render_macos_web_plist(
    exe: &Path,
    cli_args: &[String],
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
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.anix.agent.web</string>
    <key>ProgramArguments</key>
    <array>
{arg_lines}    </array>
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
fn render_linux_web_systemd_unit(exe: &Path, cli_args: &[String], path_env: &str) -> String {
    let quoted_args = cli_args
        .iter()
        .map(|a| format!("\"{}\"", a.replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"[Unit]
Description=Anix Agent WebUI Proxy Gateway
After=network-online.target anix-agent.service
Wants=network-online.target anix-agent.service

[Service]
Type=simple
ExecStart="{}" {}
Restart=on-failure
RestartSec=2
Environment="PATH={}"

[Install]
WantedBy=default.target
"#,
        exe.display(),
        quoted_args,
        path_env
    )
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
/// with window style `0` (`SW_HIDE`, no popup console window) and a sane working directory instead
/// of `C:\WINDOWS\system32`.
pub fn build_windows_hidden_launcher_vbs(exe: &Path, args: &[String], work_dir: &Path) -> String {
    let mut cmdline = format!("\"{}\"", exe.display());
    for arg in args {
        cmdline.push(' ');
        cmdline.push('"');
        cmdline.push_str(arg);
        cmdline.push('"');
    }
    format!(
        "Set shell = CreateObject(\"WScript.Shell\")\r\n\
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
            Path::new("/Users/me/.local/state/anix-agent/daemon.log"),
            "/opt/homebrew/bin:/usr/bin:/bin",
        );
        assert!(plist.contains("<string>dev.anix.agent</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(plist.contains("/Users/me/.local/bin/anix-agent"));

        let unit = render_linux_systemd_unit(
            Path::new("/home/me/.local/bin/anix-agent"),
            Path::new("/home/me/.local/state/anix-agent/host.sock"),
            "/usr/local/bin:/usr/bin",
        );
        assert!(unit.contains("ExecStart=\"/home/me/.local/bin/anix-agent\" daemon"));
        assert!(unit.contains("Restart=on-failure"));

        let web_spec = WebServiceSpec {
            bind: "0.0.0.0:3777".parse().unwrap(),
            sock_path: PathBuf::from("/Users/me/.local/state/anix-agent/host.sock"),
            no_auth: false,
            dev_ui: None,
        };
        let web_plist = render_macos_web_plist(
            Path::new("/Users/me/.local/bin/anix-agent"),
            &web_spec.cli_args(),
            Path::new("/Users/me/.local/state/anix-agent/web.log"),
            "/opt/homebrew/bin:/usr/bin:/bin",
        );
        assert!(web_plist.contains("<string>dev.anix.agent.web</string>"));
        assert!(web_plist.contains("<string>0.0.0.0:3777</string>"));
        assert!(!web_plist.contains("--proxy-only"));
        assert!(!web_plist.contains("--token"));

        let web_unit = render_linux_web_systemd_unit(
            Path::new("/home/me/.local/bin/anix-agent"),
            &web_spec.cli_args(),
            "/usr/local/bin:/usr/bin",
        );
        assert!(web_unit.contains("After=network-online.target anix-agent.service"));
        assert!(web_unit.contains("\"0.0.0.0:3777\""));
        assert!(!web_unit.contains("--proxy-only"));

        let win_vbs = build_windows_hidden_launcher_vbs(
            Path::new(r"C:\Users\lenovo\.local\bin\anix-agent.exe"),
            &web_spec.cli_args(),
            Path::new(r"C:\Users\lenovo"),
        );
        assert!(win_vbs.contains("CreateObject(\"WScript.Shell\")"));
        assert!(win_vbs.contains("shell.CurrentDirectory = \"C:\\Users\\lenovo\""));
        assert!(win_vbs.contains(", 0, False"));
        assert!(win_vbs.contains("\"\"0.0.0.0:3777\"\""));
        assert!(!win_vbs.contains("--proxy-only"));
    }
}
