//! Local discovery of built-in ACP profiles and native Layer 1 `anix` models for `list_agents`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::profiles::{load_profile, resolve_command_on_path};

/// Discovery entry returned by `list_agents`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEntry {
    pub profile: String,
    pub kind: String,
    pub command: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

/// Discover all built-in ACP profiles + native Layer 1 `anix` on this machine.
pub fn discover_agents() -> Vec<AgentEntry> {
    let mut entries = Vec::new();

    for name in ["agy", "codex", "claude", "gemini", "dsh"] {
        if let Ok(p) = load_profile(name) {
            let resolved = resolve_command_on_path(&p.command);
            entries.push(AgentEntry {
                profile: p.name,
                kind: "acp".to_owned(),
                command: p.command,
                installed: resolved.is_some(),
                resolved_path: resolved.map(|r| r.display().to_string()),
                models: Vec::new(),
                install_hint: p.install_hint,
            });
        }
    }

    let anix_resolved = resolve_anix_binary();
    let anix_models = anix_resolved
        .as_deref()
        .map(query_anix_offline_models)
        .unwrap_or_default();
    entries.push(AgentEntry {
        profile: "anix".to_owned(),
        kind: "anix-native".to_owned(),
        command: "anix".to_owned(),
        installed: anix_resolved.is_some(),
        resolved_path: anix_resolved.map(|r| r.display().to_string()),
        models: anix_models,
        install_hint: Some("Install Layer 1 `anix` into ~/.local/bin/anix or $PATH".to_owned()),
    });

    entries
}

pub(crate) fn resolve_anix_binary() -> Option<PathBuf> {
    workbench_proto::resolve_anix_bin(None).ok()
}

pub(crate) fn resolve_anix_agent_binary() -> Option<PathBuf> {
    workbench_proto::resolve_anix_agent_bin()
}

fn query_anix_offline_models(anix_bin: &Path) -> Vec<String> {
    let Ok(out) = Command::new(anix_bin)
        .args(["models", "--json", "--offline"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    if let Some(providers) = v.get("providers").and_then(Value::as_array) {
        for p in providers {
            let pname = p.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(ms) = p.get("models").and_then(Value::as_array) {
                for m in ms {
                    if let Some(mid) = m.as_str() {
                        if pname.is_empty() {
                            models.push(mid.to_owned());
                        } else {
                            models.push(format!("{pname}/{mid}"));
                        }
                    }
                }
            }
        }
    }
    models
}
