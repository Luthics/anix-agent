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

use workbench_core::hostclient::HostClient;

#[cfg(target_os = "macos")]
const LAUNCHD_LABEL: &str = "dev.anix.agent";

#[cfg(target_os = "linux")]
const SYSTEMD_UNIT: &str = "anix-agent.service";

#[cfg(target_os = "windows")]
const WINDOWS_TASK: &str = "AnixAgentDaemon";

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
        let installed = Command::new("schtasks")
            .args(["/Query", "/TN", WINDOWS_TASK])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ServiceInfo {
            installed,
            backend: "Task Scheduler",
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

    cmd.spawn()
        .map_err(|e| format!("failed spawning background `anix-agent daemon`: {e}"))?;

    wait_for_socket_ready(sock_path, Duration::from_secs(5))
}

pub fn wait_for_socket_ready(sock_path: &Path, timeout: Duration) -> Result<(), String> {
    let web_sock = HostClient::web_socket_path(sock_path);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let host_ok = HostClient::try_connect(sock_path).is_some();
        #[cfg(unix)]
        let web_ok = std::os::unix::net::UnixStream::connect(&web_sock).is_ok();
        #[cfg(not(unix))]
        let web_ok = true;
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
        let tr = format!(
            "\"{}\" daemon --socket \"{}\"",
            exe.display(),
            sock_path.display()
        );
        run_cmd(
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
        )?;
        let _ = run_cmd("schtasks", &["/Run", "/TN", WINDOWS_TASK]);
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
        let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_TASK]);
        run_cmd("schtasks", &["/Delete", "/TN", WINDOWS_TASK, "/F"])?;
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
        run_cmd("schtasks", &["/Run", "/TN", WINDOWS_TASK])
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
        let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_TASK]);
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
        let _ = run_cmd("schtasks", &["/End", "/TN", WINDOWS_TASK]);
        run_cmd("schtasks", &["/Run", "/TN", WINDOWS_TASK])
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

/// Convenience helper for checking whether `io::Error` indicates daemon is offline.
#[allow(dead_code)]
pub fn is_not_running_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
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
    }
}
