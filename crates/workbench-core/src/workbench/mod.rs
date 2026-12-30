//! UI-agnostic Layer 3 workbench core (`WorkbenchHost` + `SessionRuntime` + `TimelineProjection`).
//!
//! Strictly zero `ratatui` or `crossterm` imports: this module defines the clean architectural
//! seam that will split directly into `crates/workbench-core` and `crates/workbench-proto` in
//! Step 2 so TUI, WebUI, and Tauri Desktop share one runtime engine.

pub mod approval;
pub mod elicitation;
pub mod runtime;
pub mod timeline;

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use crate::approve::ApprovalServer;
use crate::config::{AgentConfig, AgentState};
use crate::models::{ModelsCacheFile, ModelsFile, query_anix_models, resolve_context_window};
use crate::session::{
    ConfiguredProvider, SessionStore, format_provider_model, parse_provider_model_spec,
};
use crate::worker::WorkerSpec;

pub use approval::{
    ApprovalDecision, ApprovalQueue, ApprovalSummary, EnqueueApprovalOutcome, QueuedApproval,
    ResolvedApproval,
};
pub use elicitation::{
    ElicitationDecision, ElicitationMode, ElicitationQueue, ElicitationSummary, QueuedElicitation,
};
pub use runtime::{
    ActiveToolSnapshot, QueuedPrompt, RuntimeEffect, SessionRuntime, SessionSnapshot, ToolRunState,
    TurnTpsTracker, WorkerEventOutcome, WorkerRuntime, WorkerSnapshot,
    apply_live_llm_response_stats, reconcile_cycle_end_turns,
};
pub use timeline::{
    DeltaField, JournalWriteOp, NoticeSeverity, TimelineItem, TimelineItemKind, TimelinePatch,
    TimelineProjection, TimelineSnapshot,
};
pub use workbench_proto::capabilities::{BackendCapabilities, BackendKind, EffortControlSpec};

/// Map a host [`workbench_proto::ApprovalPolicy`] to the logical ACP `mode` config value.
pub fn acp_mode_for_policy(policy: workbench_proto::ApprovalPolicy) -> &'static str {
    match policy {
        workbench_proto::ApprovalPolicy::Plan => "plan",
        workbench_proto::ApprovalPolicy::Ask => "default",
        workbench_proto::ApprovalPolicy::Auto => "auto",
    }
}

/// Process-wide Layer 3 workbench host owning global configuration, model catalogs, the
/// `ApprovalServer`, and one or more live [`SessionRuntime`] instances.
///
/// - Single-session frontends (like `anix-agent` TUI) focus one active session in `sessions`.
/// - Multi-session frontends (WebUI / Desktop) can hold many concurrent `SessionRuntime`s across
///   projects inside the same host.
#[derive(Debug)]
pub struct WorkbenchHost {
    pub store: SessionStore,
    pub anix_bin: PathBuf,
    pub acp_bin: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub base_shell: Option<String>,
    pub sandbox: Option<String>,
    pub approval_server: Option<ApprovalServer>,

    pub agent_config_path: PathBuf,
    pub agent_config: AgentConfig,
    pub agent_state_path: PathBuf,
    pub agent_state: AgentState,
    pub models_file_path: PathBuf,
    pub models_file: ModelsFile,
    pub models_cache: ModelsCacheFile,
    pub configured_providers: Vec<ConfiguredProvider>,
    pub kernel_default_provider: Option<String>,
    pub kernel_default_model: Option<String>,
    pub models_refreshing: bool,
    /// Optional embedded Hive gateway Maildir injected as `ANIX_HIVE` into every worker.
    pub hive_inbox: Option<PathBuf>,
    pub host_web_sock: Option<PathBuf>,

    sessions: BTreeMap<String, SessionRuntime>,
    active_session_id: String,
}

impl WorkbenchHost {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: SessionStore,
        anix_bin: PathBuf,
        acp_bin: Option<PathBuf>,
        config_file: Option<PathBuf>,
        base_shell: Option<String>,
        sandbox: Option<String>,
        approval_server: Option<ApprovalServer>,
        agent_config_path: PathBuf,
        agent_config: AgentConfig,
        agent_state_path: PathBuf,
        agent_state: AgentState,
        models_file_path: PathBuf,
        models_file: ModelsFile,
        models_cache: ModelsCacheFile,
        configured_providers: Vec<ConfiguredProvider>,
        kernel_default_provider: Option<String>,
        kernel_default_model: Option<String>,
        initial_session: SessionRuntime,
    ) -> Self {
        let active_session_id = initial_session.id().to_owned();
        let mut sessions = BTreeMap::new();
        sessions.insert(active_session_id.clone(), initial_session);
        Self {
            store,
            anix_bin,
            acp_bin,
            config_file,
            base_shell,
            sandbox,
            approval_server,
            agent_config_path,
            agent_config,
            agent_state_path,
            agent_state,
            models_file_path,
            models_file,
            models_cache,
            configured_providers,
            kernel_default_provider,
            kernel_default_model,
            models_refreshing: false,
            hive_inbox: None,
            host_web_sock: None,
            sessions,
            active_session_id,
        }
    }

    pub fn active_session_id(&self) -> &str {
        &self.active_session_id
    }

    pub fn active_session(&self) -> &SessionRuntime {
        self.sessions
            .get(&self.active_session_id)
            .expect("WorkbenchHost always maintains an active session")
    }

    pub fn active_session_mut(&mut self) -> &mut SessionRuntime {
        self.sessions
            .get_mut(&self.active_session_id)
            .expect("WorkbenchHost always maintains an active session")
    }

    /// Replace the active session slot (used by single-session TUI switches like `/resume`, `/new`,
    /// `/clear`, `/import`, `/acp`).
    pub fn replace_active_session(&mut self, next: SessionRuntime) {
        self.sessions.remove(&self.active_session_id);
        let next_id = next.id().to_owned();
        self.sessions.insert(next_id.clone(), next);
        self.active_session_id = next_id;
    }

    /// Open an additional concurrent session (for multi-session WebUI / Desktop).
    pub fn open_session(&mut self, session: SessionRuntime, focus: bool) -> String {
        let id = session.id().to_owned();
        self.sessions.insert(id.clone(), session);
        if focus {
            self.active_session_id = id.clone();
        }
        id
    }

    /// Switch active focus to an already-open session by ID.
    pub fn focus_session(&mut self, session_id: &str) -> bool {
        if self.sessions.contains_key(session_id) {
            self.active_session_id = session_id.to_owned();
            true
        } else {
            false
        }
    }

    pub fn session(&self, session_id: &str) -> Option<&SessionRuntime> {
        self.sessions.get(session_id)
    }

    pub fn session_mut(&mut self, session_id: &str) -> Option<&mut SessionRuntime> {
        self.sessions.get_mut(session_id)
    }

    pub fn open_session_ids(&self) -> Vec<&str> {
        self.sessions.keys().map(String::as_str).collect()
    }

    pub fn sessions_iter(&self) -> impl Iterator<Item = (&String, &SessionRuntime)> {
        self.sessions.iter()
    }

    pub fn sessions_iter_mut(&mut self) -> impl Iterator<Item = (&String, &mut SessionRuntime)> {
        self.sessions.iter_mut()
    }

    pub fn open_session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Remove a closed session (never removes the last remaining active session).
    pub fn close_session(&mut self, session_id: &str) -> Option<SessionRuntime> {
        if self.sessions.len() <= 1 {
            return None;
        }
        let removed = self.sessions.remove(session_id)?;
        if self.active_session_id == session_id
            && let Some(first) = self.sessions.keys().next().cloned()
        {
            self.active_session_id = first;
        }
        Some(removed)
    }

    /// Reload `models.toml` and offline `anix models` catalog without network I/O.
    pub fn reload_catalog_offline(&mut self) -> Option<String> {
        let (mf, warn) = ModelsFile::load_at(&self.models_file_path);
        self.models_file = mf;
        if let Ok(cat) = query_anix_models(&self.anix_bin, self.config_file.as_deref(), None, true)
        {
            self.configured_providers = cat.to_configured_providers();
            self.kernel_default_provider = cat.default_provider;
            self.kernel_default_model = cat.default_model;
        }
        warn.or_else(|| {
            self.models_file
                .check_dangling_providers(&self.configured_providers)
        })
    }

    /// Infer the wire dialect (`anthropic`, `openai-responses`, `openai-compat`) for a provider.
    pub fn dialect_for_provider(&self, provider: Option<&str>) -> Option<&str> {
        let p = provider
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")?;
        if let Some(cp) = self
            .configured_providers
            .iter()
            .find(|cp| cp.name.eq_ignore_ascii_case(p))
            && let Some(d) = cp.inferred_dialect()
        {
            return Some(d);
        }
        let low = p.to_ascii_lowercase();
        if low.contains("anthropic") {
            Some("anthropic")
        } else if low.contains("responses") {
            Some("openai-responses")
        } else if low.contains("compat") {
            Some("openai-compat")
        } else {
            None
        }
    }

    /// Recompute `draft_model`, `draft_provider`, and `draft_max_tokens` for the active session.
    pub fn refresh_active_draft_defaults(&mut self) {
        let active_id = self.active_session_id.clone();
        self.refresh_session_draft_defaults(&active_id);
    }

    /// Recompute `draft_model`, `draft_provider`, and `draft_max_tokens` for a specific open session,
    /// preserving ACP profile/model/context semantics without overwriting them with native defaults.
    pub fn refresh_session_draft_defaults(&mut self, session_id: &str) {
        let Some(sess) = self.sessions.get(session_id) else {
            return;
        };
        if let Some(prof) = sess.meta.acp_profile.clone() {
            let draft_model = sess.meta.model.clone().unwrap_or_else(|| prof.clone());
            let draft_provider = format!("acp:{prof}");
            let draft_max_tokens = sess
                .seeded_acp_context
                .map(|c| c.max_tokens)
                .or(sess.meta.last_context_max_tokens)
                .unwrap_or(0);
            if let Some(sess_mut) = self.sessions.get_mut(session_id) {
                sess_mut.draft_model = draft_model;
                sess_mut.draft_provider = draft_provider;
                sess_mut.draft_max_tokens = draft_max_tokens;
            }
            return;
        }
        let agent_path = sess.meta.agent_path.clone();
        let meta_model = sess.meta.model.clone();
        let meta_provider = sess.meta.provider.clone();
        let (cfg_model, cfg_provider, max_tok) = self.store.preview_agent_defaults(
            &agent_path,
            self.kernel_default_provider.as_deref(),
            self.kernel_default_model.as_deref(),
            &self.configured_providers,
        );
        let draft_model = meta_model.or(cfg_model).unwrap_or_else(|| "default".into());
        let draft_provider = meta_provider.or(cfg_provider).unwrap_or_else(|| "-".into());
        let draft_max_tokens = resolve_context_window(
            &self.models_file,
            &self.models_cache,
            Some(&draft_provider),
            &draft_model,
        )
        .map(|w| w.tokens)
        .unwrap_or(max_tok);
        if let Some(sess_mut) = self.sessions.get_mut(session_id) {
            sess_mut.draft_model = draft_model;
            sess_mut.draft_provider = draft_provider;
            sess_mut.draft_max_tokens = draft_max_tokens;
        }
    }

    /// Build a fully resolved [`WorkerSpec`] for spawning a worker inside the active session.
    #[allow(clippy::too_many_arguments)]
    pub fn build_active_worker_spec(
        &self,
        id: String,
        agent_path: PathBuf,
        wal_path: PathBuf,
        inbox_dir: PathBuf,
        leaf: Option<u64>,
        model: Option<String>,
        provider: Option<String>,
        reasoning_effort: Option<String>,
        notify_dir: Option<PathBuf>,
        idle_timeout_secs: u64,
    ) -> WorkerSpec {
        self.build_worker_spec_for_session(
            &self.active_session_id,
            id,
            agent_path,
            wal_path,
            inbox_dir,
            leaf,
            model,
            provider,
            reasoning_effort,
            notify_dir,
            idle_timeout_secs,
        )
    }

    /// Build a fully resolved [`WorkerSpec`] for a specific open session without altering focus.
    #[allow(clippy::too_many_arguments)]
    pub fn build_worker_spec_for_session(
        &self,
        session_id: &str,
        id: String,
        agent_path: PathBuf,
        wal_path: PathBuf,
        inbox_dir: PathBuf,
        leaf: Option<u64>,
        model: Option<String>,
        provider: Option<String>,
        reasoning_effort: Option<String>,
        notify_dir: Option<PathBuf>,
        idle_timeout_secs: u64,
    ) -> WorkerSpec {
        let sess = self
            .sessions
            .get(session_id)
            .unwrap_or_else(|| self.active_session());
        let eff_model = model.as_deref().unwrap_or(&sess.draft_model);
        let eff_provider = provider.as_deref().or_else(|| {
            let p = sess.draft_provider.trim();
            (!p.is_empty() && p != "-").then_some(p)
        });
        let eff_dialect = self.dialect_for_provider(eff_provider);
        let max_tokens = resolve_context_window(
            &self.models_file,
            &self.models_cache,
            eff_provider,
            eff_model,
        )
        .map(|w| w.tokens);
        let effort_params = Some(
            self.models_file
                .resolve_effort_profile(eff_provider, eff_dialect, eff_model)
                .resolve_params(reasoning_effort.as_deref()),
        );
        let is_main = id == "main";
        let worker_cwd = if sess.meta.cwd.is_dir() {
            sess.meta.cwd.clone()
        } else {
            self.store.cwd.clone()
        };
        WorkerSpec {
            id,
            session_id: sess.meta.id.clone(),
            anix_bin: self.anix_bin.clone(),
            agent_path,
            cwd: worker_cwd,
            wal_path,
            inbox_dir,
            leaf,
            config_file: self.config_file.clone(),
            provider,
            model,
            max_tokens,
            max_turns: self.agent_config.max_turns,
            reasoning_effort,
            effort_params,
            base_shell: self.base_shell.clone(),
            approve_sock: self
                .approval_server
                .as_ref()
                .map(|s| s.socket_path().to_path_buf())
                .unwrap_or_default(),
            sandbox: self.sandbox.clone(),
            notify_dir,
            idle_timeout_secs,
            self_exe: None,
            acp_profile: if is_main {
                sess.meta.acp_profile.clone()
            } else {
                None
            },
            acp_bin: self.acp_bin.clone(),
            acp_resume_session: if is_main {
                sess.meta.acp_session_id.clone()
            } else {
                None
            },
            acp_log_path: if is_main && sess.meta.acp_profile.is_some() {
                Some(sess.session_dir.join("acp-bridge.jsonl"))
            } else {
                None
            },
            acp_mode: if is_main && sess.meta.acp_profile.is_some() {
                Some(
                    sess.meta
                        .acp_mode
                        .clone()
                        .unwrap_or_else(|| acp_mode_for_policy(sess.approvals.policy).to_owned()),
                )
            } else {
                None
            },
            acp_mux_sock: None,
            hive_inbox: self.hive_inbox.clone(),
            host_web_sock: self.host_web_sock.clone(),
            is_delegated: sess.meta.parent_session_id.is_some() || sess.meta.delegated_by.is_some(),
        }
    }

    /// Collect deduplicated canonical `provider/model` candidates across kernel defaults,
    /// configured providers, `models.toml`, recent state history, and live model cache.
    pub fn collect_known_models(
        &self,
        active_provider: Option<&str>,
        extra_leading: &[String],
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push_unique = |spec: String| {
            let t = spec.trim();
            if !t.is_empty() && t != "default" && t != "-" && seen.insert(t.to_ascii_lowercase()) {
                out.push(t.to_owned());
            }
        };

        for item in extra_leading {
            push_unique(item.clone());
        }
        if let Some(ref dm) = self.kernel_default_model {
            let m = dm.trim();
            if !m.is_empty() && m != "default" {
                push_unique(format_provider_model(
                    self.kernel_default_provider.as_deref(),
                    m,
                ));
            }
        }
        for cp in &self.configured_providers {
            for m in &cp.models {
                push_unique(format_provider_model(Some(&cp.name), m));
            }
        }
        for (prov, entries) in &self.models_file.models {
            for m in entries.keys() {
                push_unique(format_provider_model(Some(prov), m));
            }
        }
        for raw in &self.agent_state.recent_models {
            let r = raw.trim();
            if r.is_empty() || r == "default" || r == "-" || r.starts_with("acp:") {
                continue;
            }
            if !r.contains('/') {
                let (p, m) =
                    parse_provider_model_spec(r, &self.configured_providers, active_provider);
                push_unique(format_provider_model(p.as_deref(), &m));
            } else {
                let (head, _) = r.split_once('/').unwrap_or(("", r));
                let head_is_known = self
                    .configured_providers
                    .iter()
                    .any(|cp| cp.name.eq_ignore_ascii_case(head))
                    || active_provider.is_some_and(|ap| ap.eq_ignore_ascii_case(head))
                    || matches!(
                        head.to_ascii_lowercase().as_str(),
                        "openai-responses" | "openai-compat" | "anthropic"
                    );
                if head_is_known {
                    let (p, m) =
                        parse_provider_model_spec(r, &self.configured_providers, active_provider);
                    push_unique(format_provider_model(p.as_deref(), &m));
                } else {
                    let owners: Vec<&ConfiguredProvider> = self
                        .configured_providers
                        .iter()
                        .filter(|cp| cp.models.iter().any(|m| m == r))
                        .collect();
                    if owners.len() == 1 {
                        push_unique(format_provider_model(Some(&owners[0].name), r));
                    } else {
                        push_unique(r.to_owned());
                    }
                }
            }
        }
        for cp in &self.configured_providers {
            if let Some(models) = self.models_cache.providers.get(&cp.name) {
                for m in models {
                    push_unique(format_provider_model(Some(&cp.name), &m.id));
                }
            }
        }
        for (prov, models) in &self.models_cache.providers {
            if self.configured_providers.iter().any(|cp| cp.name == *prov) {
                continue;
            }
            for m in models {
                push_unique(format_provider_model(Some(prov), &m.id));
            }
        }
        out
    }

    /// Gracefully shut down every worker across all open sessions.
    pub fn shutdown_all_sessions(&mut self) {
        for sess in self.sessions.values_mut() {
            sess.shutdown_all_workers();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Instant;

    use crate::session::SessionMeta;
    use workbench_proto::ApprovalPolicy;

    use super::*;

    fn dummy_session(id: &str, acp_profile: Option<&str>) -> SessionRuntime {
        let mut meta = SessionMeta {
            id: id.into(),
            title: format!("Session {id}"),
            cwd: PathBuf::from("/tmp/proj"),
            agent_path: PathBuf::from("/tmp/default.agent"),
            active_wal: PathBuf::from(format!("/tmp/{id}/wal.jsonl")),
            active_leaf: None,
            model: Some("gpt-5".into()),
            provider: Some("openai-responses".into()),
            reasoning_effort: Some("high".into()),
            approval_policy: ApprovalPolicy::Ask,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            acp_profile: acp_profile.map(str::to_owned),
            acp_session_id: None,
            acp_mode: None,
            import_source: None,
            external_session_id: None,
            last_context_tokens: None,
            last_context_max_tokens: None,
            last_supports_compact: None,
            reply_seq: 0,
            completion_seq: 0,
            read_seq: 0,
            manually_unread: false,
            last_preview: None,
            parent_session_id: None,
            parent_node: None,
            parent_bot_id: None,
            goal_id: None,
            delegated_by: None,
            workspace_mode: None,
            worktree_branch: None,
            worktree_repo_root: None,
            workflow_run_id: None,
            workflow_step_key: None,
            source: None,
            muted_in_sidebar: false,
            remote_children: Vec::new(),
            visual_ui_spec_version: 0,
            injected_contexts: std::collections::BTreeMap::new(),
            auto_resume: None,
            prev_session_id: None,
        };
        if let Some(p) = acp_profile {
            meta.provider = Some(format!("acp:{p}"));
        }
        SessionRuntime::new(
            PathBuf::from(format!("/tmp/{id}")),
            meta,
            false,
            "gpt-5".into(),
            "openai-responses".into(),
            256_000,
            ApprovalPolicy::Ask,
            HashSet::new(),
            false,
        )
    }

    #[test]
    fn session_snapshot_serializes_cleanly_for_web_and_desktop() {
        let mut sess = dummy_session("s-alpha", None);
        sess.timeline
            .push_user_message("main", "implement step 1", false);
        let snap = sess.snapshot(Instant::now());
        assert_eq!(snap.session_id, "s-alpha");
        assert!(snap.capabilities.supports_wal_tree);
        assert_eq!(snap.timeline.items.len(), 1);

        let json = serde_json::to_string(&snap).expect("serialize SessionSnapshot");
        let parsed: SessionSnapshot =
            serde_json::from_str(&json).expect("deserialize SessionSnapshot");
        assert_eq!(parsed.session_id, "s-alpha");
        assert_eq!(parsed.timeline.items.len(), 1);
    }

    #[test]
    fn acp_session_capabilities_reflect_backend_constraints() {
        let sess = dummy_session("s-acp", Some("agy"));
        assert!(sess.capabilities.is_acp());
        assert!(!sess.capabilities.supports_wal_tree);
        assert!(!sess.capabilities.supports_fork);
        assert!(!sess.capabilities.supports_rewind);
        assert!(!sess.capabilities.supports_compact);
    }
}
