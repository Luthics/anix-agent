//! Data-only ACP agent launch profiles (`profiles/*.toml`).
//!
//! Profiles contain ONLY command invocation metadata and compatibility notes—never tokens,
//! credentials, or vendor login logic.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use workbench_proto::{AcpProfileStatusDto, InstallAcpProfileResponse};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProfile {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub default_permission: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub install_hint: Option<String>,
    /// Optional npm/bun global package spec for 1-click install (e.g. `@agentclientprotocol/codex-acp`).
    #[serde(default)]
    pub npm_package: Option<String>,
    /// Optional explicit argv for custom user profiles (executed directly without a shell).
    #[serde(default)]
    pub install_argv: Vec<String>,
    /// Whether this ACP backend safely supports sharing a single long-lived server process across
    /// multiple concurrent sessions via [`crate::mux::AcpMuxPool`] (empirically verified for
    /// `agy` and `codex`). Defaults to `false` so unverified backends stay isolated per session.
    #[serde(default)]
    pub multiplex: bool,
}

fn user_extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
    {
        let home = PathBuf::from(home);
        dirs.push(home.join(".bun").join("bin"));
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".npm-global").join("bin"));
        dirs.push(home.join(".cargo").join("bin"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(appdata).join("npm"));
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    dirs
}

/// Check whether `command` exists as an executable path, on `$PATH`, in common user global bin
/// folders (`~/.bun/bin`, `~/.local/bin`, `%APPDATA%\npm`), or in known desktop install locations
/// for bundled ACP CLIs (such as DeepSeek Harness `dsh`).
pub fn resolve_command_on_path(command: &str) -> Option<PathBuf> {
    if let Some(found) = workbench_proto::resolve_command_on_path(command) {
        return Some(found);
    }
    if Path::new(command).components().count() == 1 {
        for dir in user_extra_bin_dirs() {
            if let Some(found) = workbench_proto::resolve_exe_candidate(&dir.join(command)) {
                return Some(found);
            }
        }
    }
    if command.eq_ignore_ascii_case("dsh") {
        return resolve_dsh_desktop_cli();
    }
    None
}

fn resolve_dsh_desktop_cli() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        candidates.push(
            PathBuf::from(local_app_data)
                .join("Programs")
                .join("DeepSeek Harness")
                .join("resources")
                .join("runtime")
                .join("cli")
                .join("bin")
                .join("dsh.cmd"),
        );
    }
    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
    {
        let home = PathBuf::from(home);
        candidates.push(
            home.join("AppData")
                .join("Local")
                .join("Programs")
                .join("DeepSeek Harness")
                .join("resources")
                .join("runtime")
                .join("cli")
                .join("bin")
                .join("dsh.cmd"),
        );
        candidates.push(
            home.join("Applications")
                .join("DeepSeek Harness.app")
                .join("Contents")
                .join("Resources")
                .join("runtime")
                .join("cli")
                .join("bin")
                .join("dsh"),
        );
        candidates.push(
            home.join(".local")
                .join("share")
                .join("deepseek-harness")
                .join("resources")
                .join("runtime")
                .join("cli")
                .join("bin")
                .join("dsh"),
        );
    }
    candidates.push(PathBuf::from(
        "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh",
    ));
    candidates.push(PathBuf::from(
        "/opt/DeepSeek Harness/resources/runtime/cli/bin/dsh",
    ));
    for cand in candidates {
        if let Some(found) = workbench_proto::resolve_exe_candidate(&cand) {
            return Some(found);
        }
    }
    None
}

const BUILTIN_PROFILES: &[(&str, &str)] = &[
    ("agy", include_str!("../profiles/agy.toml")),
    ("claude", include_str!("../profiles/claude.toml")),
    ("codex", include_str!("../profiles/codex.toml")),
    ("dsh", include_str!("../profiles/dsh.toml")),
];

const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_INSTALL_OUTPUT_BYTES: usize = 4096;

fn is_valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn user_profiles_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("anix-agent").join("profiles"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("anix-agent")
                .join("profiles")
        })
}

/// Resolve a controlled, shell-free `(executable, args, preview)` install plan for `profile`.
pub fn resolve_install_command(
    profile: &AgentProfile,
) -> Result<(PathBuf, Vec<String>, String), String> {
    if !profile.install_argv.is_empty() {
        let bin = profile.install_argv[0].trim();
        if bin.is_empty() {
            return Err("profile `install_argv[0]` is empty".into());
        }
        let Some(exe) = resolve_command_on_path(bin) else {
            return Err(format!("installer `{bin}` is not available on PATH"));
        };
        let args: Vec<String> = profile.install_argv[1..].to_vec();
        let preview = profile.install_argv.join(" ");
        return Ok((exe, args, preview));
    }

    if let Some(pkg) = profile
        .npm_package
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !pkg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'/' | b'-' | b'_' | b'.'))
            || pkg.contains("..")
        {
            return Err(format!("invalid npm_package spec `{pkg}`"));
        }
        if let Some(bun) = resolve_command_on_path("bun") {
            return Ok((
                bun,
                vec!["add".into(), "-g".into(), pkg.into()],
                format!("bun add -g {pkg}"),
            ));
        }
        if let Some(npm) = resolve_command_on_path("npm") {
            return Ok((
                npm,
                vec!["install".into(), "-g".into(), pkg.into()],
                format!("npm install -g {pkg}"),
            ));
        }
        return Err(format!(
            "neither `bun` nor `npm` was found on PATH (manual install: npm i -g {pkg})"
        ));
    }

    Err(profile
        .install_hint
        .clone()
        .unwrap_or_else(|| "this engine requires manual installation".into()))
}

fn build_profile_status(profile: &AgentProfile, builtin: bool) -> AcpProfileStatusDto {
    let resolved = resolve_command_on_path(&profile.command);
    let install_plan = resolve_install_command(profile);
    let (installable, install_command) = match &install_plan {
        Ok((_, _, preview)) => (true, Some(preview.clone())),
        Err(_) => (false, None),
    };
    let install_hint = profile.install_hint.clone().or_else(|| {
        install_plan
            .err()
            .filter(|_| profile.npm_package.is_some() || !profile.install_argv.is_empty())
    });
    AcpProfileStatusDto {
        id: profile.name.clone(),
        title: profile
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| profile.name.clone()),
        command: profile.command.clone(),
        installed: resolved.is_some(),
        resolved_path: resolved.map(|p| p.display().to_string()),
        installable,
        install_command,
        install_hint,
        builtin,
    }
}

/// Discover all built-in (`agy`, `claude`, `codex`, `dsh`) and user-defined
/// (`~/.config/anix-agent/profiles/*.toml`) ACP profiles along with their live host install status.
pub fn discover_profile_statuses() -> Vec<AcpProfileStatusDto> {
    discover_profile_statuses_with_extra_dir(user_profiles_dir().as_deref())
}

pub fn discover_profile_statuses_with_extra_dir(
    extra_dir: Option<&Path>,
) -> Vec<AcpProfileStatusDto> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for (id, _) in BUILTIN_PROFILES {
        if let Ok(profile) = load_profile(id) {
            seen.insert(profile.name.to_ascii_lowercase());
            out.push(build_profile_status(&profile, true));
        }
    }

    if let Some(dir) = extra_dir
        && let Ok(rd) = fs::read_dir(dir)
    {
        let mut custom_paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect();
        custom_paths.sort();
        for path in custom_paths {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_profile_id(stem) || seen.contains(&stem.to_ascii_lowercase()) {
                continue;
            }
            if let Ok(mut profile) = read_profile_file(&path) {
                if profile.name.trim().is_empty() {
                    profile.name = stem.to_owned();
                }
                seen.insert(profile.name.to_ascii_lowercase());
                out.push(build_profile_status(&profile, false));
            }
        }
    }

    out
}

fn truncate_utf8_tail(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut start = raw.len() - max_bytes;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &raw[start..])
}

/// Run the controlled installer declared in a known ACP profile TOML (`npm_package` or `install_argv`)
/// and re-probe whether the engine executable is now installed.
pub fn install_profile(spec: &str) -> Result<InstallAcpProfileResponse, String> {
    let clean = spec.trim();
    if !is_valid_profile_id(clean) {
        return Err(format!(
            "invalid ACP profile id `{clean}` (allowed: ASCII letters, digits, `-`, `_`)"
        ));
    }
    let profile = load_profile(clean)?;

    if let Some(existing) = resolve_command_on_path(&profile.command) {
        return Ok(InstallAcpProfileResponse {
            ok: true,
            profile: profile.name,
            installed: true,
            resolved_path: Some(existing.display().to_string()),
            command_ran: None,
            output: "Already installed.".into(),
            error: None,
        });
    }

    let (exe, args, preview) = resolve_install_command(&profile)?;

    let mut cmd = Command::new(&exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning `{preview}`: {e}"))?;

    // Drain stdout & stderr concurrently so verbose package-manager output can never deadlock a full OS pipe.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + INSTALL_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting on `{preview}`: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let mut combined = String::new();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    if !stdout.trim().is_empty() {
        combined.push_str(stdout.trim());
    }
    if !stderr.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr.trim());
    }
    let trimmed_output = truncate_utf8_tail(&combined, MAX_INSTALL_OUTPUT_BYTES);

    let Some(exit_status) = status else {
        return Ok(InstallAcpProfileResponse {
            ok: false,
            profile: profile.name,
            installed: false,
            resolved_path: None,
            command_ran: Some(preview),
            output: trimmed_output,
            error: Some(format!(
                "install timed out after {}s",
                INSTALL_TIMEOUT.as_secs()
            )),
        });
    };

    let resolved = resolve_command_on_path(&profile.command);
    let ok = exit_status.success() && resolved.is_some();
    let error = if !exit_status.success() {
        Some(format!(
            "installer exited with code {}",
            exit_status.code().unwrap_or(-1)
        ))
    } else if resolved.is_none() {
        Some(format!(
            "installer succeeded, but `{}` was still not found on PATH",
            profile.command
        ))
    } else {
        None
    };

    Ok(InstallAcpProfileResponse {
        ok,
        profile: profile.name,
        installed: resolved.is_some(),
        resolved_path: resolved.map(|p| p.display().to_string()),
        command_ran: Some(preview),
        output: trimmed_output,
        error,
    })
}

/// Load a profile from an explicit `.toml` path, `./profiles/`, `~/.config/anix-agent/profiles/`,
/// next to the binary, or the compiled-in default profiles (`agy`, `codex`, `claude`, `dsh`).
pub fn load_profile(spec: &str) -> Result<AgentProfile, String> {
    let direct = PathBuf::from(spec);
    if direct.is_file() {
        return read_profile_file(&direct);
    }

    let short = spec.strip_suffix(".toml").unwrap_or(spec);
    let filename = format!("{short}.toml");

    let mut candidates = vec![PathBuf::from("profiles").join(&filename)];
    if let Some(dir) = user_profiles_dir() {
        candidates.push(dir.join(&filename));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("profiles").join(&filename));
        candidates.push(dir.join("../share/anix-agent/profiles").join(&filename));
    }

    for candidate in &candidates {
        if candidate.is_file() {
            return read_profile_file(candidate);
        }
    }

    if let Some((_, raw)) = BUILTIN_PROFILES.iter().find(|(name, _)| *name == short) {
        return toml::from_str(raw)
            .map_err(|e| format!("invalid built-in TOML for `{short}`: {e}"));
    }

    Err(format!(
        "profile `{spec}` not found (checked: {}; built-ins: agy, codex, claude, dsh)",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Detect whether an Antigravity (`agy`) session to be resumed lives in the Antigravity Desktop
/// App data directory (`~/.gemini/antigravity`) instead of the CLI default (`antigravity-cli`).
///
/// `agy acp --stdio` defaults to `--app-data-dir antigravity-cli` and refuses to load Desktop
/// conversations unless `--app-data-dir antigravity` is passed explicitly.
pub fn detect_agy_app_data_dir_override(
    profile: &str,
    resume_session: Option<&str>,
) -> Option<&'static str> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))?;
    detect_agy_app_data_dir_override_in(&PathBuf::from(home), profile, resume_session)
}

pub fn detect_agy_app_data_dir_override_in(
    home: &Path,
    profile: &str,
    resume_session: Option<&str>,
) -> Option<&'static str> {
    if !profile.eq_ignore_ascii_case("agy") {
        return None;
    }
    let sid = resume_session.map(str::trim).filter(|s| !s.is_empty())?;
    if sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return None;
    }
    let gemini = home.join(".gemini");
    let cli_conv = gemini
        .join("antigravity-cli")
        .join("conversations")
        .join(format!("{sid}.pb"));
    let cli_brain = gemini.join("antigravity-cli").join("brain").join(sid);
    if cli_conv.is_file() || cli_brain.is_dir() {
        return None;
    }
    let app_conv = gemini
        .join("antigravity")
        .join("conversations")
        .join(format!("{sid}.pb"));
    let app_brain = gemini.join("antigravity").join("brain").join(sid);
    if app_conv.is_file() || app_brain.is_dir() {
        return Some("antigravity");
    }
    None
}

fn read_profile_file(path: &Path) -> Result<AgentProfile, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed reading profile `{}`: {e}", path.display()))?;
    toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_profiles_parse() {
        for (name, _) in BUILTIN_PROFILES {
            let p = load_profile(name).expect("builtin profile parses");
            assert_eq!(p.name, *name);
            assert!(!p.command.is_empty());
            assert!(p.title.as_deref().is_some_and(|t| !t.is_empty()));
        }
    }

    #[test]
    fn discover_profile_statuses_includes_builtins_and_custom_toml() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-acp-profiles-discover-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("custom-bot.toml"),
            r#"
name = "custom-bot"
title = "Custom Bot"
command = "definitely-not-installed-anix-test-bin"
install_hint = "Install custom-bot manually"
"#,
        )
        .unwrap();

        let statuses = discover_profile_statuses_with_extra_dir(Some(&tmp));
        let ids: Vec<&str> = statuses.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"agy"));
        assert!(ids.contains(&"claude"));
        assert!(ids.contains(&"codex"));
        assert!(ids.contains(&"dsh"));
        assert!(ids.contains(&"custom-bot"));

        let custom = statuses.iter().find(|s| s.id == "custom-bot").unwrap();
        assert!(!custom.builtin);
        assert!(!custom.installed);
        assert!(!custom.installable);
        assert_eq!(custom.title, "Custom Bot");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn install_profile_rejects_traversal_and_unknown_ids() {
        assert!(install_profile("../etc/passwd").is_err());
        assert!(install_profile("codex;rm -rf /").is_err());
        assert!(install_profile("nonexistent-acp-engine-xyz").is_err());
    }

    #[test]
    fn detects_antigravity_desktop_app_data_dir_override() {
        let tmp = std::env::temp_dir().join(format!("anix-agy-dir-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cli_id = "11111111-1111-1111-1111-111111111111";
        let app_id = "22222222-2222-2222-2222-222222222222";
        fs::create_dir_all(tmp.join(".gemini/antigravity-cli/brain").join(cli_id)).unwrap();
        fs::create_dir_all(tmp.join(".gemini/antigravity/brain").join(app_id)).unwrap();

        assert_eq!(
            detect_agy_app_data_dir_override_in(&tmp, "agy", Some(cli_id)),
            None
        );
        assert_eq!(
            detect_agy_app_data_dir_override_in(&tmp, "agy", Some(app_id)),
            Some("antigravity")
        );
        assert_eq!(
            detect_agy_app_data_dir_override_in(&tmp, "codex", Some(app_id)),
            None
        );
        assert_eq!(
            detect_agy_app_data_dir_override_in(&tmp, "agy", Some("../escape")),
            None
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
