//! Declarative backend capability model shared across TUI, WebUI, and Desktop clients.
//!
//! Frontends inspect [`BackendCapabilities`] instead of branching on backend-specific
//! `is_acp` / native checks.

use serde::{Deserialize, Serialize};

/// Underlying execution backend driving a workbench session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackendKind {
    /// Native Layer 1 `anix` kernel with WAL DAG, rewind/fork, compact, and worktrees.
    NativeAnix,
    /// External coding agent bridged via `anix-acp bridge` (e.g. `agy`, `claude`, `codex`, `gemini`).
    Acp { profile: String },
}

/// Unified reasoning-effort / thought-level control exposed to any UI surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffortControlSpec {
    /// Optional ACP `config_id` required by `set_config_option` (None for native `anix` effort).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_id: Option<String>,
    /// Currently active effort / thought level (if announced or configured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// Valid selectable levels (e.g. `["off", "low", "medium", "high", "xhigh"]` or ACP options).
    #[serde(default)]
    pub available: Vec<String>,
}

/// Human-readable display metadata for an announced model option (e.g. from ACP `configOptions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOptionInfo {
    /// Exact wire ID sent back to the backend on `set_model` / `set_config_option`.
    pub id: String,
    /// Clean human-readable label (e.g. `DeepSeek-V4.1-Flash`).
    pub label: String,
    /// Optional provider / account group label (e.g. `DeepSeek Account`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// Human-readable display metadata for a backend-announced permission / execution mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeOptionInfo {
    /// Exact wire ID sent back to the backend on `set_config_option` (e.g. `agent-full-access`, `acceptEdits`).
    pub id: String,
    /// Clean human-readable label (e.g. `Full access`, `Auto review`, `Workspace access`).
    pub label: String,
    /// Optional concise description advertised by the backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional group label (e.g. `Sandbox Modes`, `Permission Profiles`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// Unified permission / execution mode selector when the backend advertises native modes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeControlSpec {
    /// Optional ACP `config_id` required by `set_config_option` (typically `"mode"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_id: Option<String>,
    /// Currently active backend mode ID (if announced or configured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// Backend-advertised selectable mode options in display order.
    #[serde(default)]
    pub options: Vec<ModeOptionInfo>,
}

/// Infer the aligned Host [`crate::ApprovalPolicy`] for a backend-native ACP mode ID so the
/// Host `ApprovalQueue` never conflicts with the backend's own permission preset.
pub fn policy_for_acp_mode(mode_id: &str) -> crate::ApprovalPolicy {
    let low = mode_id.trim().to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "plan" | "architect" | "readonly" | "read-only" | "read_only"
    ) || low.contains("read-only")
        || low.contains("readonly")
    {
        crate::ApprovalPolicy::Plan
    } else if matches!(
        low.as_str(),
        "auto"
            | "agent-full-access"
            | "full-access"
            | "full_access"
            | "danger-full-access"
            | "bypasspermissions"
            | "dangerously-skip-permissions"
            | "turbo"
            | "dontask"
            | "yolo"
    ) || low.contains("full-access")
        || low.contains("full_access")
        || low.contains("bypass")
    {
        crate::ApprovalPolicy::Auto
    } else {
        crate::ApprovalPolicy::Ask
    }
}

/// Canonical virtual ACP mode ID for Antigravity (`agy`) sessions routed to the dedicated
/// `--dangerously-skip-permissions` mux pool (zero-review / no-sandbox Turbo mode).
pub const AGY_BYPASS_MODE_ID: &str = "bypassPermissions";

/// Returns `true` when an Antigravity (`agy`) session mode requests the dedicated
/// `--dangerously-skip-permissions` server pool.
pub fn is_agy_bypass_mode(profile: &str, mode: Option<&str>) -> bool {
    if !profile.eq_ignore_ascii_case("agy") {
        return false;
    }
    mode.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "bypasspermissions" | "turbo" | "dangerously-skip-permissions" | "yolo"
        )
    })
}

/// Returns `true` when switching between `running_mode` and `desired_mode` crosses a
/// process-level ACP server flag boundary (requiring a mux pool switch rather than an
/// in-place `session/set_config_option`).
pub fn acp_mode_requires_pool_switch(
    profile: Option<&str>,
    running_mode: Option<&str>,
    desired_mode: Option<&str>,
) -> bool {
    let Some(prof) = profile else {
        return false;
    };
    is_agy_bypass_mode(prof, running_mode) != is_agy_bypass_mode(prof, desired_mode)
}

/// Display metadata for Antigravity's synthetic process-level Turbo / no-review mode.
pub fn agy_bypass_mode_option() -> ModeOptionInfo {
    ModeOptionInfo {
        id: AGY_BYPASS_MODE_ID.to_owned(),
        label: "Turbo".to_owned(),
        description: Some(
            "Auto-approve all tools without review or sandbox (--dangerously-skip-permissions)."
                .to_owned(),
        ),
        group: None,
    }
}

/// Default Antigravity (`agy`) permission modes seeded on cold/sleeping ACP sessions so the
/// permission switcher (including `Turbo`) stays usable before `agy acp --stdio` spawns.
/// Live `run_start` announcements supersede these defaults automatically.
pub fn default_agy_mode_options() -> Vec<ModeOptionInfo> {
    vec![
        ModeOptionInfo {
            id: "default".to_owned(),
            label: "Default".to_owned(),
            description: Some("Ask before edits and commands, per your permission settings.".to_owned()),
            group: None,
        },
        ModeOptionInfo {
            id: "accept-edits".to_owned(),
            label: "Accept edits".to_owned(),
            description: Some("Approve file edits in the workspace without asking.".to_owned()),
            group: None,
        },
        ModeOptionInfo {
            id: "auto".to_owned(),
            label: "Auto".to_owned(),
            description: Some("Approve edits and safe commands; ask before irreversible actions.".to_owned()),
            group: None,
        },
        agy_bypass_mode_option(),
        ModeOptionInfo {
            id: "plan".to_owned(),
            label: "Plan".to_owned(),
            description: Some("Plan carefully before executing a task.".to_owned()),
            group: None,
        },
    ]
}

/// Optional ACP session capabilities announced on `run_start` by `anix-acp bridge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpRunStartMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Direct OS PID of the ACP server subprocess when not running behind a shared mux pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_pid: Option<u32>,
    #[serde(default)]
    pub available_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_options: Vec<ModelOptionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_config_id: Option<String>,
    #[serde(default)]
    pub available_thought_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_config_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mode_options: Vec<ModeOptionInfo>,
    /// Whether the ACP backend advertised `loadSession` (safe to idle-sleep and respawn).
    #[serde(default)]
    pub supports_load_session: bool,
    /// Whether the ACP backend supports native lossless mid-turn steering (never via `session/cancel`).
    #[serde(default)]
    pub supports_native_steer: bool,
    /// Whether the ACP backend advertises `sessionCapabilities.fork` (`session/fork`).
    #[serde(default)]
    pub supports_fork: bool,
    /// Native slash commands advertised by the ACP backend (e.g. `goal`, `plan`, `compact`, `boost`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_commands: Vec<String>,
}

/// Declarative capability snapshot for the active session backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    pub kind: BackendKind,
    pub supports_wal_tree: bool,
    pub supports_rewind: bool,
    pub supports_fork: bool,
    pub supports_compact: bool,
    pub supports_worktree_isolation: bool,
    /// Backend-announced selectable models (populated by ACP `run_start`; empty for native `anix`,
    /// which resolves models from `models.toml` + `/models` cache).
    #[serde(default)]
    pub available_models: Vec<String>,
    /// Optional structured display metadata (human label + group) for `available_models`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_options: Vec<ModelOptionInfo>,
    /// Unified effort / thought control metadata when the backend exposes selectable levels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<EffortControlSpec>,
    /// Backend-announced permission / execution modes (when exposed via ACP `configOptions`/`modes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Box<ModeControlSpec>>,
    /// External ACP session identifier (when bridged via `anix-acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_session_id: Option<String>,
    /// Whether an ACP backend advertised `loadSession` (safe to idle-sleep and later resume).
    #[serde(default)]
    pub supports_load_session: bool,
    /// Whether the active backend supports lossless mid-turn steering (`Send now` / `Alt+M`).
    #[serde(default)]
    pub supports_native_steer: bool,
    /// Native slash commands advertised by the ACP backend (e.g. `goal`, `plan`, `compact`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_commands: Vec<String>,
}

impl BackendCapabilities {
    /// Construct capabilities for a native Layer 1 `anix` session.
    pub fn for_native(effort: Option<String>) -> Self {
        Self {
            kind: BackendKind::NativeAnix,
            supports_wal_tree: true,
            supports_rewind: true,
            supports_fork: true,
            supports_compact: true,
            supports_worktree_isolation: true,
            available_models: Vec::new(),
            model_options: Vec::new(),
            effort: Some(EffortControlSpec {
                config_id: None,
                current: effort,
                available: vec![
                    "off".into(),
                    "minimal".into(),
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into(),
                    "max".into(),
                ],
            }),
            mode: None,
            external_session_id: None,
            supports_load_session: true,
            // Native `anix` automatically injects Maildir messages at the next lossless tool-step
            // boundary; it does not require an explicit mid-turn `Send now` / `_session/steering` RPC.
            supports_native_steer: false,
            available_commands: Vec::new(),
        }
    }

    /// Construct capabilities for an ACP-bridged session.
    pub fn for_acp(profile: impl Into<String>, external_session_id: Option<String>) -> Self {
        let profile = profile.into();
        let lower = profile.trim().to_ascii_lowercase();
        let default_steer = matches!(lower.as_str(), "agy" | "codex" | "claude");
        let default_fork = external_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && matches!(lower.as_str(), "agy" | "codex");
        let default_mode = if lower == "agy" {
            Some(Box::new(ModeControlSpec {
                config_id: Some("mode".into()),
                current: None,
                options: default_agy_mode_options(),
            }))
        } else {
            None
        };
        Self {
            kind: BackendKind::Acp { profile },
            supports_wal_tree: false,
            supports_rewind: false,
            supports_fork: default_fork,
            supports_compact: false,
            supports_worktree_isolation: false,
            available_models: Vec::new(),
            model_options: Vec::new(),
            effort: None,
            mode: default_mode,
            external_session_id,
            supports_load_session: false,
            supports_native_steer: default_steer,
            available_commands: Vec::new(),
        }
    }

    /// Construct capabilities from optional ACP session metadata.
    pub fn from_session_meta(
        acp_profile: Option<&str>,
        acp_session_id: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Self {
        match acp_profile {
            Some(profile) => Self::for_acp(profile, acp_session_id.map(str::to_owned)),
            None => Self::for_native(reasoning_effort.map(str::to_owned)),
        }
    }

    pub fn is_acp(&self) -> bool {
        matches!(self.kind, BackendKind::Acp { .. })
    }

    pub fn acp_profile(&self) -> Option<&str> {
        match &self.kind {
            BackendKind::Acp { profile } => Some(profile.as_str()),
            BackendKind::NativeAnix => None,
        }
    }

    pub fn effort_config_id(&self) -> Option<&str> {
        self.effort.as_ref().and_then(|e| e.config_id.as_deref())
    }

    pub fn effort_levels(&self) -> &[String] {
        self.effort
            .as_ref()
            .map(|e| e.available.as_slice())
            .unwrap_or(&[])
    }

    /// Seed persisted `acp_mode` and `reasoning_effort` into cold ACP capabilities so UIs
    /// display exact saved settings before the ACP worker spawns.
    pub fn seed_acp_session_prefs(
        &mut self,
        acp_mode: Option<&str>,
        reasoning_effort: Option<&str>,
    ) {
        if !self.is_acp() {
            return;
        }
        if let Some(m) = acp_mode.map(str::trim).filter(|s| !s.is_empty()) {
            let mode = self.mode.get_or_insert_with(|| {
                Box::new(ModeControlSpec {
                    config_id: None,
                    current: None,
                    options: Vec::new(),
                })
            });
            if mode.current.is_none() {
                mode.current = Some(m.to_owned());
            }
        }
        if let Some(eff) = reasoning_effort
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        {
            let effort = self.effort.get_or_insert_with(|| EffortControlSpec {
                config_id: None,
                current: None,
                available: Vec::new(),
            });
            if effort.current.is_none() {
                effort.current = Some(eff.to_owned());
            }
        }
    }

    /// Seed cached ACP profile models & thought levels for a cold/unwarmed ACP session.
    ///
    /// Live `run_start` announcements always supersede cached entries.
    pub fn apply_cached_acp_models(
        &mut self,
        available_models: &[String],
        model_options: &[ModelOptionInfo],
        effort_levels: &[String],
    ) {
        if !self.is_acp() {
            return;
        }
        if self.available_models.is_empty() && !available_models.is_empty() {
            self.available_models = available_models.to_vec();
        }
        if self.model_options.is_empty() && !model_options.is_empty() {
            self.model_options = model_options.to_vec();
        }
        if !effort_levels.is_empty() {
            let effort = self.effort.get_or_insert_with(|| EffortControlSpec {
                config_id: None,
                current: None,
                available: Vec::new(),
            });
            if effort.available.is_empty() {
                effort.available = effort_levels.to_vec();
            }
        }
    }

    /// Update backend capabilities from an ACP `run_start` announcement.
    pub fn apply_acp_run_start(&mut self, meta: &AcpRunStartMeta) {
        if let Some(ref sid) = meta.session_id {
            self.external_session_id = Some(sid.clone());
        }
        if meta.supports_load_session {
            self.supports_load_session = true;
        }
        self.supports_native_steer = meta.supports_native_steer;
        self.supports_fork = meta.supports_fork;
        if !meta.available_commands.is_empty() {
            self.available_commands = meta.available_commands.clone();
            if self
                .available_commands
                .iter()
                .any(|c| c.trim_start_matches('/').eq_ignore_ascii_case("compact"))
            {
                self.supports_compact = true;
            }
        }
        if !meta.available_models.is_empty() {
            self.available_models = meta.available_models.clone();
        }
        if !meta.model_options.is_empty() {
            self.model_options = meta.model_options.clone();
        }
        if meta.thought_config_id.is_some()
            || !meta.available_thought_levels.is_empty()
            || meta.thought_level.is_some()
        {
            let effort = self.effort.get_or_insert_with(|| EffortControlSpec {
                config_id: None,
                current: None,
                available: Vec::new(),
            });
            if meta.thought_config_id.is_some() {
                effort.config_id = meta.thought_config_id.clone();
            }
            if !meta.available_thought_levels.is_empty() {
                effort.available = meta.available_thought_levels.clone();
            }
            if meta.thought_level.is_some() {
                effort.current = meta.thought_level.clone();
            }
        }
        if meta.mode_config_id.is_some()
            || !meta.mode_options.is_empty()
            || meta.active_mode.is_some()
        {
            let mode = self.mode.get_or_insert_with(|| {
                Box::new(ModeControlSpec {
                    config_id: None,
                    current: None,
                    options: Vec::new(),
                })
            });
            if meta.mode_config_id.is_some() {
                mode.config_id = meta.mode_config_id.clone();
            }
            if !meta.mode_options.is_empty() {
                mode.options = meta.mode_options.clone();
            }
            if meta.active_mode.is_some() {
                mode.current = meta.active_mode.clone();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_and_acp_capabilities_serialize_and_apply_run_start() {
        let native = BackendCapabilities::for_native(Some("high".into()));
        assert!(!native.is_acp());
        assert!(native.supports_wal_tree);
        assert!(native.supports_rewind);
        assert!(native.supports_fork);
        assert!(native.supports_compact);
        assert!(native.supports_worktree_isolation);

        let mut acp = BackendCapabilities::for_acp("agy", None);
        assert!(acp.is_acp());
        assert!(!acp.supports_wal_tree);

        acp.apply_acp_run_start(&AcpRunStartMeta {
            session_id: Some("uuid-1234".into()),
            acp_pid: None,
            available_models: vec!["claude-opus-5-5".into()],
            model_options: Vec::new(),
            thought_level: Some("medium".into()),
            thought_config_id: Some("thought_level".into()),
            available_thought_levels: vec!["low".into(), "medium".into(), "high".into()],
            mode_config_id: Some("mode".into()),
            active_mode: Some("agent-full-access".into()),
            mode_options: vec![
                ModeOptionInfo {
                    id: "read-only".into(),
                    label: "Read-only".into(),
                    description: Some("Requires approval to edit files".into()),
                    group: None,
                },
                ModeOptionInfo {
                    id: "agent-full-access".into(),
                    label: "Full access".into(),
                    description: Some("Unrestricted access".into()),
                    group: None,
                },
            ],
            supports_load_session: true,
            supports_native_steer: true,
            supports_fork: true,
            available_commands: vec!["goal".into(), "compact".into()],
        });

        assert_eq!(
            policy_for_acp_mode("read-only"),
            crate::ApprovalPolicy::Plan
        );
        assert_eq!(
            policy_for_acp_mode("workspace-write"),
            crate::ApprovalPolicy::Ask
        );
        assert_eq!(policy_for_acp_mode("agent"), crate::ApprovalPolicy::Ask);
        assert_eq!(
            policy_for_acp_mode("agent-full-access"),
            crate::ApprovalPolicy::Auto
        );
        assert_eq!(
            policy_for_acp_mode("bypassPermissions"),
            crate::ApprovalPolicy::Auto
        );
        assert_eq!(policy_for_acp_mode("turbo"), crate::ApprovalPolicy::Auto);
        assert!(is_agy_bypass_mode("agy", Some(AGY_BYPASS_MODE_ID)));
        assert!(is_agy_bypass_mode("agy", Some("turbo")));
        assert!(!is_agy_bypass_mode("agy", Some("auto")));
        assert!(!is_agy_bypass_mode("claude", Some(AGY_BYPASS_MODE_ID)));
        assert!(acp_mode_requires_pool_switch(
            Some("agy"),
            Some("auto"),
            Some(AGY_BYPASS_MODE_ID),
        ));
        assert!(acp_mode_requires_pool_switch(
            Some("agy"),
            Some(AGY_BYPASS_MODE_ID),
            Some("default"),
        ));
        assert!(!acp_mode_requires_pool_switch(
            Some("agy"),
            Some("default"),
            Some("auto"),
        ));
        assert!(!acp_mode_requires_pool_switch(
            Some("claude"),
            Some("default"),
            Some(AGY_BYPASS_MODE_ID),
        ));

        let json = serde_json::to_string(&acp).expect("serialize capabilities");
        let back: BackendCapabilities =
            serde_json::from_str(&json).expect("deserialize capabilities");
        assert_eq!(back, acp);
    }

    #[test]
    fn cached_acp_models_seed_cold_session_without_overwriting_live_options() {
        let mut acp = BackendCapabilities::for_acp("agy", None);
        let cached_opts = vec![ModelOptionInfo {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            group: Some("Google".into()),
        }];
        acp.apply_cached_acp_models(
            &["gemini-4-neon".into(), "claude-opus-5-5".into()],
            &cached_opts,
            &["low".into(), "high".into()],
        );
        assert_eq!(
            acp.available_models,
            vec!["gemini-4-neon".to_owned(), "claude-opus-5-5".to_owned()]
        );
        assert_eq!(acp.model_options, cached_opts);
        assert_eq!(
            acp.effort.as_ref().map(|e| e.available.clone()),
            Some(vec!["low".to_owned(), "high".to_owned()])
        );

        // Live `run_start` supersedes cached options, and subsequent cached calls never overwrite live data.
        acp.apply_acp_run_start(&AcpRunStartMeta {
            session_id: Some("sess-1".into()),
            acp_pid: None,
            available_models: vec!["live-model".into()],
            model_options: vec![ModelOptionInfo {
                id: "live-model".into(),
                label: "Live Model".into(),
                group: None,
            }],
            thought_level: Some("xhigh".into()),
            thought_config_id: Some("reasoning_effort".into()),
            available_thought_levels: vec!["medium".into(), "xhigh".into()],
            mode_config_id: None,
            active_mode: None,
            mode_options: Vec::new(),
            supports_load_session: true,
            supports_native_steer: true,
            supports_fork: false,
            available_commands: Vec::new(),
        });
        acp.apply_cached_acp_models(
            &["stale-cached".into()],
            &[ModelOptionInfo {
                id: "stale-cached".into(),
                label: "Stale".into(),
                group: None,
            }],
            &["low".into()],
        );
        assert_eq!(acp.available_models, vec!["live-model".to_owned()]);
        assert_eq!(acp.model_options.len(), 1);
        assert_eq!(acp.model_options[0].id, "live-model");
        assert_eq!(
            acp.effort.as_ref().map(|e| e.available.clone()),
            Some(vec!["medium".to_owned(), "xhigh".to_owned()])
        );
    }

    #[test]
    fn cold_agy_capabilities_expose_turbo_mode_before_worker_wakes() {
        let mut acp = BackendCapabilities::for_acp("agy", Some("ext-1".into()));
        acp.seed_acp_session_prefs(Some(AGY_BYPASS_MODE_ID), Some("medium"));
        let mode = acp.mode.as_ref().expect("agy cold capabilities must expose mode options");
        assert_eq!(mode.current.as_deref(), Some(AGY_BYPASS_MODE_ID));
        assert!(
            mode.options
                .iter()
                .any(|o| o.id == AGY_BYPASS_MODE_ID && o.label == "Turbo"),
            "cold agy session must include Turbo option"
        );
    }
}
