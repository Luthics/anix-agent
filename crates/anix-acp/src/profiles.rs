//! Data-only ACP agent launch profiles (`profiles/*.toml`).
//!
//! Profiles contain ONLY command invocation metadata and compatibility notes—never tokens,
//! credentials, or vendor login logic.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProfile {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub default_permission: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub install_hint: Option<String>,
    /// Whether this ACP backend safely supports sharing a single long-lived server process across
    /// multiple concurrent sessions via [`crate::mux::AcpMuxPool`] (empirically verified for
    /// `agy` and `codex`). Defaults to `false` so unverified backends stay isolated per session.
    #[serde(default)]
    pub multiplex: bool,
}

/// Check whether `command` exists as an executable path, on `$PATH`, or in known desktop install
/// locations for bundled ACP CLIs (such as DeepSeek Harness `dsh`).
pub fn resolve_command_on_path(command: &str) -> Option<PathBuf> {
    if let Some(found) = workbench_proto::resolve_command_on_path(command) {
        return Some(found);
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
    ("gemini", include_str!("../profiles/gemini.toml")),
    ("codex", include_str!("../profiles/codex.toml")),
    ("claude", include_str!("../profiles/claude.toml")),
    ("dsh", include_str!("../profiles/dsh.toml")),
];

/// Load a profile from an explicit `.toml` path, `./profiles/`, `~/.config/anix-agent/profiles/`,
/// next to the binary, or the compiled-in default profiles (`agy`, `gemini`, `codex`, `claude`).
pub fn load_profile(spec: &str) -> Result<AgentProfile, String> {
    let direct = PathBuf::from(spec);
    if direct.is_file() {
        return read_profile_file(&direct);
    }

    let short = spec.strip_suffix(".toml").unwrap_or(spec);
    let filename = format!("{short}.toml");

    let mut candidates = vec![PathBuf::from("profiles").join(&filename)];
    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
    {
        let home = PathBuf::from(home);
        candidates.push(
            home.join(".config")
                .join("anix-agent")
                .join("profiles")
                .join(&filename),
        );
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
        "profile `{spec}` not found (checked: {}; built-ins: agy, gemini, codex, claude, dsh)",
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
        }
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
