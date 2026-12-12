//! Shared cross-platform executable & home directory lookup helpers.
//!
//! Single source of truth for locating `anix` (Layer 1) and `anix-agent` across
//! `workbench-core`, `anix-acp`, `anix-hive`, `anix-web`, and the root CLI.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Discover the user's home directory across Unix (`HOME`) and Windows
/// (`HOME` > `USERPROFILE` > `HOMEDRIVE` + `HOMEPATH`).
pub fn discover_home_dir() -> Option<PathBuf> {
    if let Some(v) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    #[cfg(windows)]
    {
        if let Some(v) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(v));
        }
        if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
            let mut combined = drive;
            combined.push(&path);
            if !combined.is_empty() {
                return Some(PathBuf::from(combined));
            }
        }
    }
    None
}

/// Return `true` when `path` points to an existing executable file.
pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
    }
}

/// Resolve an executable candidate at `base`, checking `PATHEXT` extensions on Windows
/// (`.com`, `.exe`, `.bat`, `.cmd`) before falling back to an extensionless file.
///
/// Checking `PATHEXT` first on Windows is critical for npm/bun global shims (e.g. `codex-acp`
/// alongside `codex-acp.cmd`): the extensionless file is a POSIX `#!/bin/sh` script that
/// Windows `CreateProcessW` cannot execute, whereas `codex-acp.cmd` is the runnable shim.
pub fn resolve_exe_candidate(base: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if base.extension().is_none() {
            let exts = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
            for raw_ext in exts.split(';') {
                let ext = raw_ext.trim().trim_start_matches('.');
                if ext.is_empty() {
                    continue;
                }
                let mut cand = base.as_os_str().to_os_string();
                cand.push(".");
                cand.push(ext.to_ascii_lowercase());
                let p = PathBuf::from(cand);
                if is_executable_file(&p) {
                    return Some(p);
                }
            }
        }
    }
    if is_executable_file(base) {
        return Some(base.to_path_buf());
    }
    None
}

/// Locate `command` as an explicit path (if it contains a path separator) or on `$PATH`.
pub fn resolve_command_on_path(command: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(command);
    if direct.components().count() > 1 {
        return resolve_exe_candidate(&direct);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if let Some(found) = resolve_exe_candidate(&dir.join(command)) {
            return Some(found);
        }
    }
    None
}

/// Resolve the Layer 1 `anix` executable path:
/// `--anix-bin` > `$ANIX_BIN` > `$PATH` > `~/.local/bin/anix` > `current_exe().parent()/anix`.
pub fn resolve_anix_bin(explicit: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(p) = explicit {
        if let Some(found) = resolve_exe_candidate(p) {
            return Ok(found);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("explicit --anix-bin `{}` is not executable", p.display()),
        ));
    }
    if let Ok(env_p) = env::var("ANIX_BIN")
        && !env_p.trim().is_empty()
    {
        let p = PathBuf::from(env_p.trim());
        if let Some(found) = resolve_exe_candidate(&p) {
            return Ok(found);
        }
    }
    if let Some(found) = resolve_command_on_path("anix") {
        return Ok(found);
    }
    if let Some(home) = discover_home_dir()
        && let Some(found) = resolve_exe_candidate(&home.join(".local").join("bin").join("anix"))
    {
        return Ok(found);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
        && let Some(found) = resolve_exe_candidate(&dir.join("anix"))
    {
        return Ok(found);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Layer 1 `anix` binary not found in $PATH or ~/.local/bin/anix (install from https://github.com/Luthics/anix or pass --anix-bin)",
    ))
}

/// Resolve the `anix-agent` executable (`current_exe` > `$PATH` > `~/.local/bin/anix-agent`).
pub fn resolve_anix_agent_bin() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe()
        && exe.is_file()
    {
        return Some(exe);
    }
    if let Some(found) = resolve_command_on_path("anix-agent") {
        return Some(found);
    }
    if let Some(home) = discover_home_dir()
        && let Some(found) =
            resolve_exe_candidate(&home.join(".local").join("bin").join("anix-agent"))
    {
        return Some(found);
    }
    None
}
