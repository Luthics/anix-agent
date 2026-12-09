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

/// Check whether `command` exists as an executable path or on `$PATH`.
pub fn resolve_command_on_path(command: &str) -> Option<PathBuf> {
    workbench_proto::resolve_command_on_path(command)
}

const BUILTIN_PROFILES: &[(&str, &str)] = &[
    ("agy", include_str!("../profiles/agy.toml")),
    ("gemini", include_str!("../profiles/gemini.toml")),
    ("codex", include_str!("../profiles/codex.toml")),
    ("claude", include_str!("../profiles/claude.toml")),
];

/// Load a profile from an explicit `.toml` path, `./profiles/`, `~/.config/anix-agent/profiles/`
/// (with read-only fallback to legacy `~/.config/anix-acp/profiles/`), next to the binary, or the
/// compiled-in default profiles (`agy`, `gemini`, `codex`, `claude`).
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
        candidates.push(
            home.join(".config")
                .join("anix-acp")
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
        "profile `{spec}` not found (checked: {}; built-ins: agy, gemini, codex, claude)",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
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
}
