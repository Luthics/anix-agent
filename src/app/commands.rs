//! Slash command dispatcher, `!cmd` local shell runner, session switching, worker spawning,
//! Tree WAL fork/inspect/context views, external `$EDITOR`, and `Ctrl+Z` suspend.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::*;

impl Workbench {
    pub(super) fn provider_filter_tabs(&self) -> Vec<String> {
        if let Some(ref prof) = self.session().meta.acp_profile {
            return vec![format!("acp:{prof}")];
        }
        let mut tabs = Vec::new();
        for cp in &self.host.configured_providers {
            if !tabs
                .iter()
                .any(|x: &String| x.eq_ignore_ascii_case(&cp.name))
            {
                tabs.push(cp.name.clone());
            }
        }
        if let Some(act) = self.focused_provider()
            && !tabs.iter().any(|x| x.eq_ignore_ascii_case(&act))
        {
            tabs.push(act);
        }
        for p in self.host.models_cache.providers.keys() {
            if !tabs.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                tabs.push(p.clone());
            }
        }
        for p in self.host.models_file.models.keys() {
            if !tabs.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                tabs.push(p.clone());
            }
        }
        tabs
    }

    pub(super) fn known_models(&self) -> Vec<String> {
        let active_prov = self.focused_provider();
        let mut out = Vec::new();
        let mut push_unique = |spec: String| {
            let t = spec.trim();
            if !t.is_empty() && t != "default" && t != "-" && !out.iter().any(|x| x == t) {
                out.push(t.to_owned());
            }
        };

        // 1. Active focused worker / draft `provider/model`.
        let active_canon = self.focused_canonical_model();
        push_unique(active_canon);

        // 1b. Live models advertised by the active ACP session (e.g. `acp:agy/claude-opus-5-5-high`).
        if let Some(ref prof) = self.session().meta.acp_profile {
            let acp_prov = format!("acp:{prof}");
            let acp_models = &self.session().capabilities.available_models;
            for m in acp_models {
                push_unique(format_provider_model(Some(&acp_prov), m));
            }
            if !acp_models.is_empty() {
                return out;
            }
        }

        // 2. Static models from `anix models --json --offline` + explicit entries in `models.toml`.
        for cp in &self.host.configured_providers {
            for m in &cp.models {
                push_unique(format_provider_model(Some(&cp.name), m));
            }
        }
        for (prov, entries) in &self.host.models_file.models {
            for m in entries.keys() {
                push_unique(format_provider_model(Some(prov), m));
            }
        }

        // 3. Session meta / draft defaults.
        let sess = self.session();
        let draft_prov = (!sess.draft_provider.trim().is_empty() && sess.draft_provider != "-")
            .then_some(sess.draft_provider.as_str());
        if let Some(ref m) = sess.meta.model {
            let p = sess.meta.provider.as_deref().or(draft_prov);
            push_unique(format_provider_model(p, m));
        }
        push_unique(format_provider_model(draft_prov, &sess.draft_model));

        // 4. Recently used models from `$XDG_STATE_HOME/anix-tui/state.json`.
        for raw in &self.host.agent_state.recent_models {
            let r = raw.trim();
            if r.is_empty() || r == "default" || r == "-" || r.starts_with("acp:") {
                continue;
            }
            if !r.contains('/') {
                let (p, m) = parse_provider_model_spec(
                    r,
                    &self.host.configured_providers,
                    active_prov.as_deref(),
                );
                push_unique(format_provider_model(p.as_deref(), &m));
            } else {
                let (head, _) = r.split_once('/').unwrap_or(("", r));
                let head_is_known = self
                    .host
                    .configured_providers
                    .iter()
                    .any(|cp| cp.name.eq_ignore_ascii_case(head))
                    || active_prov
                        .as_deref()
                        .is_some_and(|ap| ap.eq_ignore_ascii_case(head))
                    || matches!(
                        head.to_ascii_lowercase().as_str(),
                        "openai-responses" | "openai-compat" | "anthropic"
                    );
                if head_is_known {
                    let (p, m) = parse_provider_model_spec(
                        r,
                        &self.host.configured_providers,
                        active_prov.as_deref(),
                    );
                    push_unique(format_provider_model(p.as_deref(), &m));
                } else {
                    let owners: Vec<&ConfiguredProvider> = self
                        .host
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

        // 5. Live-synced models cached in `$XDG_CACHE_HOME/anix-tui/models-cache.json`.
        for cp in &self.host.configured_providers {
            if let Some(models) = self.host.models_cache.providers.get(&cp.name) {
                for m in models {
                    push_unique(format_provider_model(Some(&cp.name), &m.id));
                }
            }
        }
        for (prov, models) in &self.host.models_cache.providers {
            if self
                .host
                .configured_providers
                .iter()
                .any(|cp| cp.name == *prov)
            {
                continue;
            }
            for m in models {
                push_unique(format_provider_model(Some(prov), &m.id));
            }
        }
        out
    }

    pub(super) fn filtered_models(
        &self,
        query: &str,
        provider_filter: Option<&str>,
    ) -> Vec<String> {
        let q = query.trim().to_ascii_lowercase();
        let active_prov = self.focused_provider();
        self.known_models()
            .into_iter()
            .filter(|spec| {
                if let Some(pf) = provider_filter {
                    let (p, _) = parse_provider_model_spec(
                        spec,
                        &self.host.configured_providers,
                        active_prov.as_deref(),
                    );
                    if !p.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(pf)) {
                        return false;
                    }
                }
                q.is_empty() || spec.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    pub(super) fn focused_provider(&self) -> Option<String> {
        let sess = self.session();
        if let Some(st) = sess.focused() {
            if !st.handle.current_provider.is_empty() {
                return Some(st.handle.current_provider.clone());
            }
            if let Some(ref p) = st.handle.spec.provider {
                return Some(p.clone());
            }
        }
        sess.meta.provider.clone().or_else(|| {
            let p = sess.draft_provider.trim();
            (!p.is_empty() && p != "-").then(|| p.to_owned())
        })
    }

    pub(super) fn focused_canonical_model(&self) -> String {
        let prov = self.focused_provider();
        let (model, _) = self.focused_model_and_effort();
        format_provider_model(prov.as_deref(), &model)
    }

    pub(super) fn resolve_effort_profile_for_spec(&self, spec: &str) -> ResolvedEffortProfile {
        let sess = self.session();
        if let Some(ref prof) = sess.meta.acp_profile
            && !sess.capabilities.effort_levels().is_empty()
        {
            let cfg_id = sess
                .capabilities
                .effort_config_id()
                .unwrap_or("thought_level");
            let tiers = sess
                .capabilities
                .effort_levels()
                .iter()
                .map(|lvl| {
                    let mut map = BTreeMap::new();
                    map.insert(cfg_id.to_owned(), serde_json::Value::String(lvl.clone()));
                    (lvl.clone(), crate::config::EffortMappingTarget::Params(map))
                })
                .collect();
            return ResolvedEffortProfile {
                source_label: format!("acp: {prof}"),
                tiers,
            };
        }
        let active_prov = self.focused_provider();
        let (prov, model) = parse_provider_model_spec(
            spec,
            &self.host.configured_providers,
            active_prov.as_deref(),
        );
        let dialect = self.dialect_for_provider(prov.as_deref());
        self.host
            .models_file
            .resolve_effort_profile(prov.as_deref(), dialect, &model)
    }

    pub(super) fn focused_model_and_effort(&self) -> (String, Option<String>) {
        let sess = self.session();
        if let Some(st) = sess.focused() {
            let model = if !st.handle.current_model.is_empty() {
                st.handle.current_model.clone()
            } else {
                st.handle
                    .spec
                    .model
                    .clone()
                    .unwrap_or_else(|| sess.draft_model.clone())
            };
            let effort = st.handle.spec.reasoning_effort.clone();
            (model, effort)
        } else {
            let model = sess
                .meta
                .model
                .clone()
                .unwrap_or_else(|| sess.draft_model.clone());
            let prov = sess.meta.provider.as_deref().or_else(|| {
                let p = sess.draft_provider.trim();
                (!p.is_empty() && p != "-").then_some(p)
            });
            let effort = sess.meta.reasoning_effort.clone().or_else(|| {
                self.host
                    .agent_state
                    .effort_for_provider_model(prov, &model)
                    .map(ToOwned::to_owned)
            });
            (model, effort)
        }
    }

    pub(super) fn saved_effort_for_model(&self, spec: &str) -> Option<String> {
        let active_canon = self.focused_canonical_model();
        let (_, active_effort) = self.focused_model_and_effort();
        if spec == active_canon {
            active_effort
        } else {
            let active_prov = self.focused_provider();
            let (prov, model) = parse_provider_model_spec(
                spec,
                &self.host.configured_providers,
                active_prov.as_deref(),
            );
            self.host
                .agent_state
                .effort_for_provider_model(prov.as_deref(), &model)
                .map(ToOwned::to_owned)
        }
    }

    pub(super) fn sync_model_picker_effort(&self, picker: &mut ModelPicker) {
        let items = self.filtered_models(&picker.query, picker.provider_filter.as_deref());
        let highlighted = items.get(picker.selected).cloned().or_else(|| {
            let q = picker.query.trim();
            if q.is_empty() {
                None
            } else if let Some(ref pf) = picker.provider_filter {
                Some(format_provider_model(Some(pf), q))
            } else {
                Some(q.to_owned())
            }
        });
        if let Some(m) = highlighted {
            picker.effort = self.saved_effort_for_model(&m);
        } else {
            let (_, active_effort) = self.focused_model_and_effort();
            picker.effort = active_effort;
        }
    }

    pub(super) fn open_model_picker(&mut self) {
        // Reload read-only `models.toml` and offline `anix models --json` so edits appear immediately.
        let warn = self.reload_catalog_offline();
        let active_canon = self.focused_canonical_model();
        let (_, active_effort) = self.focused_model_and_effort();
        let known = self.known_models();
        let selected = known.iter().position(|m| m == &active_canon).unwrap_or(0);
        let mut picker = ModelPicker {
            query: String::new(),
            provider_filter: None,
            selected,
            effort: active_effort,
            status_msg: warn,
        };
        self.sync_model_picker_effort(&mut picker);
        self.overlay = Overlay::Models(picker);
    }

    pub(super) fn start_models_refresh(&mut self, provider_filter: Option<&str>) {
        if self.host.models_refreshing {
            return;
        }
        // Re-read read-only `models.toml` on every refresh (no file watcher needed).
        let _ = self.reload_catalog_offline();

        self.host.models_refreshing = true;
        if let Overlay::Models(ref mut picker) = self.overlay {
            picker.status_msg = Some(match provider_filter {
                Some(p) => format!("running `anix models --provider {p}`…"),
                None => "running `anix models --json`…".into(),
            });
        }

        let anix_bin = self.host.anix_bin.clone();
        let config_file = self.host.config_file.clone();
        let filter_owned = provider_filter.map(ToOwned::to_owned);
        let tx = self.app_tx.clone();
        thread::spawn(move || {
            let res = match query_anix_models(
                &anix_bin,
                config_file.as_deref(),
                filter_owned.as_deref(),
                false,
            ) {
                Ok(catalog) => {
                    let configured = if filter_owned.is_none() {
                        Some(catalog.to_configured_providers())
                    } else {
                        None
                    };
                    let mut fetched = BTreeMap::new();
                    let mut ok_providers = 0usize;
                    let mut errors = Vec::new();
                    for rep in catalog.providers {
                        if rep.ok {
                            ok_providers += 1;
                            let cached: Vec<CachedModel> = rep
                                .models
                                .into_iter()
                                .filter(|m| m.source == "remote")
                                .map(|m| CachedModel {
                                    id: m.id,
                                    context_length: m.context_length,
                                    pricing: m.pricing,
                                })
                                .collect();
                            fetched.insert(rep.id, cached);
                        } else {
                            errors.push(format!(
                                "{}: {}",
                                rep.id,
                                rep.error.unwrap_or_else(|| "failed".into())
                            ));
                        }
                    }
                    ModelSyncResult {
                        configured,
                        default_provider: catalog.default_provider,
                        default_model: catalog.default_model,
                        fetched,
                        ok_providers,
                        errors,
                    }
                }
                Err(err) => ModelSyncResult {
                    configured: None,
                    default_provider: None,
                    default_model: None,
                    fetched: BTreeMap::new(),
                    ok_providers: 0,
                    errors: vec![err],
                },
            };
            let _ = tx.send(AppEvent::ModelsSynced(res));
        });
    }

    pub(super) fn handle_models_synced(&mut self, res: ModelSyncResult) {
        self.host.models_refreshing = false;
        if let Some(configured) = res.configured {
            self.host.configured_providers = configured;
        }
        if res.default_provider.is_some() {
            self.host.kernel_default_provider = res.default_provider;
        }
        if res.default_model.is_some() {
            self.host.kernel_default_model = res.default_model;
        }
        let mut total_models = 0usize;
        for (prov, models) in res.fetched {
            total_models += models.len();
            self.host.models_cache.providers.insert(prov, models);
        }
        if res.ok_providers > 0 {
            self.host.models_cache.fetched_at = now_rfc3339();
            let _ = self.host.models_cache.save_default();
        }

        let summary = if res.ok_providers > 0 && res.errors.is_empty() {
            format!(
                "synced {total_models} models from {} provider(s)",
                res.ok_providers
            )
        } else if res.ok_providers > 0 {
            format!(
                "synced {total_models} models ({} failed: {})",
                res.errors.len(),
                res.errors[0]
            )
        } else if let Some(first) = res.errors.first() {
            format!("refresh failed: {first}")
        } else {
            "no models returned".into()
        };

        if let Overlay::Models(mut picker) = std::mem::replace(&mut self.overlay, Overlay::None) {
            let items = self.filtered_models(&picker.query, picker.provider_filter.as_deref());
            if picker.selected >= items.len() {
                picker.selected = items.len().saturating_sub(1);
            }
            picker.status_msg = Some(summary);
            self.sync_model_picker_effort(&mut picker);
            self.overlay = Overlay::Models(picker);
        } else {
            self.hint_line = Some(summary);
        }
    }

    pub(super) fn switch_focused_model(
        &mut self,
        terminal: &mut UiTerminal,
        model_spec: &str,
        effort_override: Option<Option<&str>>,
    ) -> io::Result<()> {
        let raw = model_spec.trim();
        if raw.is_empty() {
            return Ok(());
        }
        let _ = self.reload_catalog_offline();

        let active_prov = self.focused_provider();
        let (active_model, _) = self.focused_model_and_effort();
        let (target_prov, target_model) =
            parse_provider_model_spec(raw, &self.host.configured_providers, active_prov.as_deref());
        if target_model.is_empty() {
            return Ok(());
        }
        let canonical = format_provider_model(target_prov.as_deref(), &target_model);
        let same_target = active_model == target_model && active_prov == target_prov;

        let final_effort = match effort_override {
            Some(explicit) => explicit.and_then(normalize_effort_input),
            None => self
                .host
                .agent_state
                .effort_for_provider_model(target_prov.as_deref(), &target_model)
                .map(ToOwned::to_owned),
        };
        let canon_for_state = canonical.clone();
        let eff_for_state = final_effort.clone();
        let write_effort = effort_override.is_some();
        let _ = self
            .host
            .agent_state
            .update_and_save(&self.host.agent_state_path, |st| {
                if !canon_for_state.starts_with("acp:") {
                    st.record_recent_model(&canon_for_state);
                }
                if write_effort {
                    st.set_model_effort(&canon_for_state, eff_for_state.as_deref());
                }
            });

        let wid = self.session().focused_worker.clone();
        if self.live_host_client().is_some() && self.session().persisted {
            let session_id = self.session().meta.id.clone();
            if let Err(err) = self.send_host_command(&ClientCommand::SetModel {
                session_id,
                model: canonical.clone(),
                effort: final_effort.clone(),
            }) {
                return self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed switching model on host: {err}"),
                );
            }
            {
                let sess = self.session_mut();
                sess.meta.provider = target_prov.clone();
                sess.meta.model = Some(target_model.clone());
                sess.meta.reasoning_effort = final_effort.clone();
                sess.meta.updated_at = now_rfc3339();
            }
            self.refresh_draft_defaults();
        } else {
            self.respawn_worker(
                terminal,
                &wid,
                None,
                None,
                Some(target_prov.clone()),
                Some(Some(target_model.clone())),
                None,
                Some(final_effort.clone()),
            )?;
        }
        let profile = self.resolve_effort_profile_for_spec(&canonical);
        let wire = profile.wire_preview(final_effort.as_deref());
        let msg = if same_target {
            let eff_label = final_effort.as_deref().unwrap_or("default");
            if final_effort.is_some() {
                format!("◈ [{wid}] {canonical} reasoning effort -> {eff_label} ({wire})")
            } else {
                format!("◈ [{wid}] {canonical} reasoning effort -> default")
            }
        } else if let Some(ref eff) = final_effort {
            format!("◈ [{wid}] switched model -> {canonical} (effort: {eff} · {wire})")
        } else {
            format!("◈ [{wid}] switched model -> {canonical}")
        };
        self.push_notice(terminal, Color::Cyan, msg)
    }

    pub(super) fn switch_session(
        &mut self,
        terminal: &mut UiTerminal,
        new_dir: PathBuf,
        mut new_meta: SessionMeta,
    ) -> io::Result<()> {
        let always_allowed = self.session().approvals.always_allowed.clone();
        self.shutdown_all_workers();
        self.local_submitted_prompts.clear();
        self.remote_items.clear();
        self.printed_items.clear();
        self.elicitation_form = None;
        let safe_leaf = resolve_resumable_leaf(&new_meta.active_wal, new_meta.active_leaf);
        if safe_leaf != new_meta.active_leaf {
            new_meta.active_leaf = safe_leaf;
            let _ = save_session_meta(&new_dir, &new_meta);
        }
        let policy = new_meta.approval_policy;
        let acp_replay_pending = new_meta.acp_profile.is_some();
        let next = SessionRuntime::new(
            new_dir,
            new_meta,
            true,
            "default".into(),
            "-".into(),
            256_000,
            policy,
            always_allowed,
            acp_replay_pending,
        );
        self.host.replace_active_session(next);
        self.refresh_draft_defaults();
        let notice = format!(
            "◈ switched to session {} ({})",
            self.session().meta.id,
            self.session().meta.title
        );
        self.push_notice(terminal, Color::Green, notice)?;
        if self.session().meta.acp_profile.is_none() {
            self.replay_active_wal(terminal)?;
        }
        self.spawn_main_worker(terminal)
    }

    pub(super) fn submit_user_input(
        &mut self,
        terminal: &mut UiTerminal,
        display: String,
        payload_text: String,
        media: Vec<(String, PathBuf)>,
    ) -> io::Result<()> {
        if media.is_empty() && payload_text.starts_with('/') {
            return self.handle_slash_command(terminal, &payload_text);
        }
        if media.is_empty() && payload_text.starts_with('!') {
            return self.run_bang_command(terminal, &payload_text);
        }

        if !self.reconnect_client.is_connected() {
            if self.input.is_empty() && !display.trim().is_empty() {
                self.input.set_text(display);
            }
            return self.push_notice(
                terminal,
                Color::Yellow,
                "⚠ host daemon is reconnecting — draft preserved in input box (run `/reconnect` to retry immediately)",
            );
        }

        let effective_display = if display.trim().is_empty() && !media.is_empty() {
            format!("[{} image(s)]", media.len())
        } else {
            display
        };
        let effective_payload_text = if payload_text.trim().is_empty() && !media.is_empty() {
            "Please inspect the attached image(s).".to_owned()
        } else {
            payload_text
        };

        // Update session title before materializing so `meta.json` lands on disk with the real title.
        if self.session().meta.title == "New session" {
            let sess = self.session_mut();
            sess.meta.title = truncate_single_line(&effective_display, 48);
            sess.meta.updated_at = now_rfc3339();
            self.persist_meta_if_materialized();
        }

        let width = self.term_width(terminal);
        let wid = self.session().focused_worker.clone();
        let prefix = if wid == "main" {
            "❯ ".to_owned()
        } else {
            format!("❯ [{wid}] ")
        };
        let mut lines = wrap_prefixed_lines(
            &effective_display,
            &prefix,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            Style::default().fg(Color::White),
            width,
        );
        lines.push(Line::default());
        self.push_lines(terminal, lines)?;

        let mut prefix_blocks: Vec<String> = Vec::new();
        if let Some(notice) = self.session_mut().pending_rewind_notice.take() {
            prefix_blocks.push(notice);
        }
        if !self.pending_bang_context.is_empty() {
            prefix_blocks.extend(std::mem::take(&mut self.pending_bang_context));
        }
        let payload = if prefix_blocks.is_empty() {
            effective_payload_text
        } else {
            format!("{}\n\n{effective_payload_text}", prefix_blocks.join("\n\n"))
        };

        // Lazily materialize draft session & spawn `main` on the very first real user prompt.
        if wid == "main" {
            self.ensure_main_worker_ready(terminal)?;
        }
        let is_remote = self
            .session()
            .workers
            .get(&wid)
            .is_some_and(|st| st.handle.is_remote());
        if is_remote {
            self.local_submitted_prompts
                .push_back((wid.clone(), payload.clone()));
            while self.local_submitted_prompts.len() > 32 {
                self.local_submitted_prompts.pop_front();
            }
        }
        if let Some(st) = self.session_mut().workers.get_mut(&wid) {
            let was_busy = st.handle.busy;
            st.awaiting_user_cycle = true;
            if st.busy_since.is_none() {
                st.busy_since = Some(Instant::now());
            }
            if let Err(err) = st.handle.send_prompt_with_media(&payload, "user", &media) {
                if is_remote {
                    self.local_submitted_prompts.pop_back();
                }
                self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed delivering prompt to `{wid}`: {err}"),
                )?;
            } else {
                if was_busy {
                    st.queued_steering
                        .push(truncate_single_line(&effective_display, 64));
                }
                self.session_mut()
                    .timeline
                    .push_user_message(&wid, effective_display, was_busy);
            }
        }
        Ok(())
    }

    pub(super) fn run_bang_command(
        &mut self,
        terminal: &mut UiTerminal,
        raw: &str,
    ) -> io::Result<()> {
        let (override_mode, cmd_str) = if let Some(rest) = raw.strip_prefix("!!") {
            (Some(BangMode::Trigger), rest.trim())
        } else if let Some(rest) = raw.strip_prefix('!') {
            (None, rest.trim())
        } else {
            return Ok(());
        };

        if cmd_str.is_empty() {
            return self.push_notice(
                terminal,
                Color::DarkGray,
                format!(
                    "usage: !<shell command> (current bang_mode={}, use `!!<cmd>` to force trigger model, or `/config bang_mode attach|trigger|silent`)",
                    self.host.agent_config.bang_mode.as_str()
                ),
            );
        }

        let cmd = cmd_str.to_owned();
        self.running_bang_cmd = Some(cmd.clone());
        self.push_notice(terminal, Color::Yellow, format!("! $ {cmd}"))?;

        let shell = self.host.agent_config.bang_shell.clone();
        let cwd = self.host.store.cwd.clone();
        let tx = self.app_tx.clone();
        thread::spawn(move || {
            let result = match std::process::Command::new(&shell)
                .args(["-c", &cmd])
                .current_dir(&cwd)
                .output()
            {
                Ok(out) => {
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    let err_s = String::from_utf8_lossy(&out.stderr);
                    if !err_s.is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&err_s);
                    }
                    BangResult {
                        cmd,
                        exit_code: out.status.code().unwrap_or(1),
                        output: combined,
                        override_mode,
                    }
                }
                Err(err) => BangResult {
                    cmd,
                    exit_code: 127,
                    output: format!("failed to spawn `{shell}`: {err}"),
                    override_mode,
                },
            };
            let _ = tx.send(AppEvent::BangDone(result));
        });
        Ok(())
    }

    pub(super) fn handle_bang_done(
        &mut self,
        terminal: &mut UiTerminal,
        res: BangResult,
    ) -> io::Result<()> {
        self.running_bang_cmd = None;
        let width = self.term_width(terminal);
        let dot_color = if res.exit_code == 0 {
            Color::Green
        } else {
            Color::Red
        };
        let mut header_spans = vec![
            Span::styled("● ", Style::default().fg(dot_color)),
            Span::styled(
                "! ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_single_line(&res.cmd, width.saturating_sub(16)),
                Style::default().fg(Color::White),
            ),
        ];
        if res.exit_code != 0 {
            header_spans.push(Span::styled(
                format!(" [rc={}]", res.exit_code),
                Style::default().fg(Color::Red),
            ));
        }
        let mut lines = vec![Line::from(header_spans)];

        let out_lines: Vec<&str> = res.output.lines().collect();
        let is_diff = looks_like_unified_diff(&res.output);
        let limit = if self.expand_details { 80 } else { 12 };
        for l in out_lines.iter().take(limit) {
            if is_diff {
                lines.extend(render_diff_line("", "", l, width));
            } else {
                lines.extend(wrap_prefixed_lines(
                    l,
                    "",
                    Style::default().fg(Color::DarkGray),
                    Style::default().fg(Color::Gray),
                    width,
                ));
            }
        }
        if out_lines.len() > limit {
            lines.push(Line::from(Span::styled(
                format!("… +{} lines (ctrl+o to expand)", out_lines.len() - limit),
                Style::default().fg(Color::DarkGray),
            )));
        }

        if let Some(st) = self.session_mut().focused_mut() {
            st.push_detail(DetailEntry::Tool {
                ts: now_rfc3339(),
                name: "!".into(),
                cmd: res.cmd.clone(),
                exit_code: Some(res.exit_code),
                output: res.output.clone(),
            });
        }

        let effective_mode = res
            .override_mode
            .unwrap_or(self.host.agent_config.bang_mode);
        let formatted_block = format!(
            "<shell_command cmd=\"{}\" exit_code=\"{}\">\n{}\n</shell_command>",
            res.cmd.replace('"', "'"),
            res.exit_code,
            res.output.trim_end()
        );

        match effective_mode {
            BangMode::Silent => {
                lines.push(Line::default());
                self.push_lines(terminal, lines)?;
            }
            BangMode::Attach => {
                self.pending_bang_context.push(formatted_block);
                lines.push(Line::from(Span::styled(
                    "  ↳ attached to next prompt (model not triggered · `/config bang_mode`)",
                    Style::default().fg(Color::DarkGray),
                )));
                lines.push(Line::default());
                self.push_lines(terminal, lines)?;
            }
            BangMode::Trigger => {
                lines.push(Line::from(Span::styled(
                    "  ↳ triggering model with command output…",
                    Style::default().fg(Color::Cyan),
                )));
                lines.push(Line::default());
                self.push_lines(terminal, lines)?;

                let wid = self.session().focused_worker.clone();
                if self.session().meta.title == "New session" {
                    let sess = self.session_mut();
                    sess.meta.title = truncate_single_line(&format!("! {}", res.cmd), 48);
                    sess.meta.updated_at = now_rfc3339();
                    self.persist_meta_if_materialized();
                }
                if wid == "main" {
                    self.ensure_main_worker_ready(terminal)?;
                }
                if let Some(st) = self.session_mut().workers.get_mut(&wid) {
                    let was_busy = st.handle.busy;
                    st.awaiting_user_cycle = true;
                    if st.busy_since.is_none() {
                        st.busy_since = Some(Instant::now());
                    }
                    let prompt = format!(
                        "I ran `{}` directly in the terminal:\n\n{}",
                        res.cmd, formatted_block
                    );
                    if let Err(err) = st.handle.send_prompt(&prompt, "user_bang") {
                        self.push_notice(
                            terminal,
                            Color::Red,
                            format!("failed delivering `!` result to `{wid}`: {err}"),
                        )?;
                    } else if was_busy {
                        st.queued_steering
                            .push(truncate_single_line(&format!("! {}", res.cmd), 64));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn handle_slash_command(
        &mut self,
        terminal: &mut UiTerminal,
        raw: &str,
    ) -> io::Result<()> {
        let mut parts = raw.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest = raw[cmd.len()..].trim();

        let Some(builtin) = resolve_builtin_slash(cmd) else {
            // Check discovered custom commands (`commands/*.md`) and skills (`skills/*/SKILL.md`).
            if let Some(entry) = self
                .custom_commands
                .iter()
                .find(|e| e.slash_name.eq_ignore_ascii_case(cmd))
                .cloned()
            {
                return self.execute_custom_slash_entry(terminal, &entry, rest);
            }
            return self.push_notice(
                terminal,
                Color::Yellow,
                format!("unknown command `{cmd}` (try /help)"),
            );
        };

        match builtin {
            BuiltinSlashCommand::Acp => self.cmd_acp(terminal, rest),
            BuiltinSlashCommand::Copy => {
                let mode = rest.trim().to_ascii_lowercase();
                if !matches!(mode.as_str(), "" | "all" | "code") {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "usage: /copy [code|all] (default: copy full last assistant reply)",
                    );
                }
                let in_mem = self.session().focused().and_then(|st| {
                    if !st.turn_reply_buf.trim().is_empty() {
                        Some(st.turn_reply_buf.clone())
                    } else if !st.last_assistant_reply.trim().is_empty() {
                        Some(st.last_assistant_reply.clone())
                    } else {
                        None
                    }
                });
                let source = in_mem.or_else(|| {
                    let (wal_path, leaf) = self.focused_wal_and_leaf();
                    load_last_assistant_reply(&wal_path, leaf)
                });
                let Some(reply) = source else {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "no assistant reply yet to copy",
                    );
                };
                let (label, payload) = if mode == "code" {
                    let Some(block) = extract_last_code_block(&reply) else {
                        return self.push_notice(
                            terminal,
                            Color::Yellow,
                            "no fenced code block found in the last assistant reply (use `/copy` for full reply)",
                        );
                    };
                    ("last code block", block)
                } else {
                    ("last reply", reply)
                };
                match write_clipboard_text(&payload) {
                    Ok(()) => {
                        let chars = payload.chars().count();
                        let line_cnt = payload.lines().count().max(1);
                        self.push_notice(
                            terminal,
                            Color::Green,
                            format!(
                                "📋 copied {label} to clipboard ({chars} chars · {line_cnt} lines)"
                            ),
                        )
                    }
                    Err(err) => self.push_notice(
                        terminal,
                        Color::Red,
                        format!("✗ clipboard copy failed: {err}"),
                    ),
                }
            }
            BuiltinSlashCommand::Diff => self.open_diff_overlay(terminal, rest),
            BuiltinSlashCommand::Hive => self.cmd_hive(terminal, rest),
            BuiltinSlashCommand::Import => self.cmd_import_session(terminal, rest),
            BuiltinSlashCommand::Memory => {
                let sub = rest.trim().to_ascii_lowercase();
                if matches!(sub.as_str(), "consolidate" | "dream" | "compact") {
                    self.submit_memory_consolidation(terminal)
                } else {
                    self.open_memory_overlay();
                    Ok(())
                }
            }
            BuiltinSlashCommand::Export => {
                let (wal_path, leaf) = self.focused_wal_and_leaf();
                let model = self.focused_canonical_model();
                let sess_id = self.session().meta.id.clone();
                let sess_title = self.session().meta.title.clone();
                let title = if sess_title.trim().is_empty() {
                    sess_id.as_str()
                } else {
                    sess_title.as_str()
                };
                let cwd_str = self.host.store.cwd.display().to_string();
                let exported_at = now_rfc3339();
                let Some(markdown) = export_wal_to_markdown(
                    &wal_path,
                    leaf,
                    ExportMetadata {
                        session_id: &sess_id,
                        title,
                        cwd: &cwd_str,
                        model: &model,
                        exported_at: &exported_at,
                    },
                ) else {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "no conversation turns yet to export",
                    );
                };

                if rest.eq_ignore_ascii_case("clipboard") {
                    return match write_clipboard_text(&markdown) {
                        Ok(()) => self.push_notice(
                            terminal,
                            Color::Green,
                            format!(
                                "📋 exported Markdown transcript to clipboard ({} chars · {} lines)",
                                markdown.chars().count(),
                                markdown.lines().count()
                            ),
                        ),
                        Err(err) => self.push_notice(
                            terminal,
                            Color::Red,
                            format!("✗ clipboard export failed: {err}"),
                        ),
                    };
                }

                let default_name = format!("anix-export-{sess_id}.md");
                let dest = if rest.is_empty() {
                    self.host.store.cwd.join(&default_name)
                } else {
                    let expanded = if let Some(after) = rest.strip_prefix("~/") {
                        crate::platform::discover_home_dir()
                            .map(|h| h.join(after))
                            .unwrap_or_else(|| PathBuf::from(rest))
                    } else {
                        let p = PathBuf::from(rest);
                        if p.is_absolute() {
                            p
                        } else {
                            self.host.store.cwd.join(p)
                        }
                    };
                    if expanded.is_dir() {
                        expanded.join(&default_name)
                    } else if expanded.extension().is_none() {
                        expanded.with_extension("md")
                    } else {
                        expanded
                    }
                };

                if let Some(parent) = dest.parent()
                    && !parent.as_os_str().is_empty()
                    && let Err(err) = std::fs::create_dir_all(parent)
                {
                    return self.push_notice(
                        terminal,
                        Color::Red,
                        format!("✗ export failed creating directory: {err}"),
                    );
                }
                match std::fs::write(&dest, markdown.as_bytes()) {
                    Ok(()) => self.push_notice(
                        terminal,
                        Color::Green,
                        format!(
                            "📝 exported conversation to {} ({} bytes · {} lines)",
                            dest.display(),
                            markdown.len(),
                            markdown.lines().count()
                        ),
                    ),
                    Err(err) => self.push_notice(
                        terminal,
                        Color::Red,
                        format!("✗ export failed writing `{}`: {err}", dest.display()),
                    ),
                }
            }
            BuiltinSlashCommand::Help => {
                let mut rows = vec![
                    "Commands:".to_owned(),
                    "  !<cmd> / !!<cmd>                 Run shell command directly (`!!` forces model trigger)".to_owned(),
                ];
                for spec in SLASH_COMMAND_SPECS {
                    let lhs = if spec.args_hint.is_empty() {
                        spec.name.to_owned()
                    } else {
                        format!("{} {}", spec.name, spec.args_hint)
                    };
                    rows.push(format!("  {lhs:<32} {}", spec.description));
                }
                rows.push(String::new());
                rows.push("Keys:".to_owned());
                rows.push("  Enter submit · \\Enter / Alt+Enter / Ctrl+J newline · Tab complete /cmd & @path".to_owned());
                rows.push("  Shift+Tab cycle mode · Ctrl+O expand · Ctrl+W workers · Ctrl+G $EDITOR · Ctrl+S stash · Esc×2 rewind · ? shortcuts".to_owned());
                self.push_notice(terminal, Color::Gray, rows.join("\n"))
            }
            BuiltinSlashCommand::StatusBar => {
                if rest.is_empty() {
                    return self.push_notice(
                        terminal,
                        Color::Gray,
                        format!(
                            "current status_bar:\n  {}\n\nDIY commands:\n  /statusbar vars                 List all {{variables}} with live values\n  /statusbar edit                 Pre-fill template in input to edit live\n  /statusbar preset <minimal|default|full|dsh|dsh2>\n  /statusbar reset                Restore default template\n  /statusbar <template>           Apply & save custom template (supports {{var}}, {{var:color+bold}}, {{?cond ...}}, {{right}}, {{nl}})",
                            self.host.agent_config.status_bar
                        ),
                    );
                }
                if rest.eq_ignore_ascii_case("vars") {
                    let vars = self.build_status_vars();
                    let mut rows = vec!["Available status_bar variables (use `{name}`, `{name:color+bold}`, `{?name ...}`, `{right}`, `{nl}`):".to_owned()];
                    for &(name, desc) in AVAILABLE_VARS {
                        let live = if name == "right" || name == "nl" {
                            "(layout)".to_owned()
                        } else {
                            vars.resolve(name)
                                .map(|(v, _)| if v.is_empty() { "(empty)".into() } else { v })
                                .unwrap_or_default()
                        };
                        rows.push(format!("  {{{name:<13}}}  {live:<22}  {desc}"));
                    }
                    return self.push_notice(terminal, Color::Gray, rows.join("\n"));
                }
                if rest.eq_ignore_ascii_case("edit") {
                    self.input
                        .set_text(format!("/statusbar {}", self.host.agent_config.status_bar));
                    self.hint_line =
                        Some("Edit template above and press Enter to save live".into());
                    return Ok(());
                }
                let new_tpl = if rest.eq_ignore_ascii_case("reset") {
                    DEFAULT_STATUS_BAR.to_owned()
                } else if let Some(preset_name) = rest.strip_prefix("preset ") {
                    match resolve_preset(preset_name.trim()) {
                        Some(p) => p.to_owned(),
                        None => {
                            return self.push_notice(
                                terminal,
                                Color::Red,
                                "unknown preset (expected: default | minimal | full | dsh | dsh2)",
                            );
                        }
                    }
                } else if let Some(p) = resolve_preset(rest) {
                    p.to_owned()
                } else {
                    rest.to_owned()
                };
                let tpl_save = new_tpl.clone();
                if let Err(err) =
                    self.host
                        .agent_config
                        .update_and_save(&self.host.agent_config_path, |c| {
                            c.status_bar = tpl_save.clone();
                        })
                {
                    self.push_notice(
                        terminal,
                        Color::Red,
                        format!("updated status_bar in memory, but save failed: {err}"),
                    )
                } else {
                    self.push_notice(
                        terminal,
                        Color::Green,
                        format!(
                            "◈ saved status_bar -> {}\n  {new_tpl}",
                            self.host.agent_config_path.display()
                        ),
                    )
                }
            }
            BuiltinSlashCommand::Rewind => self.open_rewind_picker(terminal),
            BuiltinSlashCommand::Context => self.print_context_grid(terminal),
            BuiltinSlashCommand::Config => {
                if rest.is_empty() {
                    self.overlay = Overlay::Config(ConfigPicker {
                        tab: ConfigTab::Settings,
                        selected: 0,
                        filter: String::new(),
                        status_msg: None,
                    });
                    return Ok(());
                }
                let mut sp = rest.splitn(2, char::is_whitespace);
                let key = sp.next().unwrap_or("");
                let val = sp.next().map(str::trim).unwrap_or("");
                if val.is_empty() {
                    return self.push_notice(
                        terminal,
                        Color::Red,
                        "usage: /config <key> <value> (e.g. `/config bang_mode trigger`)",
                    );
                }
                let mut preview_cfg = self.host.agent_config.clone();
                match preview_cfg.set_field(key, val) {
                    Ok(summary) => {
                        let key_s = key.to_owned();
                        let val_s = val.to_owned();
                        let save_res = self.host.agent_config.update_and_save(
                            &self.host.agent_config_path,
                            |c| {
                                let _ = c.set_field(&key_s, &val_s);
                            },
                        );
                        self.expand_details = self.host.agent_config.expand_details;
                        if key == "default_mode" {
                            let mode = self.host.agent_config.default_mode;
                            self.set_session_policy(mode);
                        }
                        if let Err(err) = save_res {
                            self.push_notice(
                                terminal,
                                Color::Red,
                                format!("updated {summary} in memory, but save failed: {err}"),
                            )
                        } else {
                            self.push_notice(
                                terminal,
                                Color::Green,
                                format!(
                                    "◈ saved {summary} -> {}",
                                    self.host.agent_config_path.display()
                                ),
                            )
                        }
                    }
                    Err(msg) => self.push_notice(terminal, Color::Red, msg),
                }
            }
            BuiltinSlashCommand::Quit => {
                self.should_quit = true;
                Ok(())
            }
            BuiltinSlashCommand::Reconnect => self.reconnect_host_now(terminal),
            BuiltinSlashCommand::Tree => {
                if !self.session().capabilities.supports_wal_tree {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "ACP sessions manage their own conversation history; /tree is only available on native `anix` sessions.",
                    );
                }
                let (wal_path, leaf) = self.focused_wal_and_leaf();
                match WalGraph::load(&wal_path, leaf) {
                    Ok(graph) if !graph.rows.is_empty() => {
                        let selected = graph
                            .rows
                            .iter()
                            .position(|r| r.is_head)
                            .unwrap_or(graph.rows.len() - 1);
                        let scroll = selected.saturating_sub(4);
                        self.overlay = Overlay::Tree {
                            graph,
                            selected,
                            scroll,
                        };
                        Ok(())
                    }
                    Ok(_) => self.push_notice(
                        terminal,
                        Color::DarkGray,
                        "WAL is empty — send a prompt first before opening /tree",
                    ),
                    Err(err) => self.push_notice(
                        terminal,
                        Color::Red,
                        format!("failed reading WAL `{}`: {err}", wal_path.display()),
                    ),
                }
            }
            BuiltinSlashCommand::Fork => {
                if !self.session().capabilities.supports_fork {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "ACP sessions manage their own conversation history; /fork is only available on native `anix` sessions.",
                    );
                }
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                let mut name: Option<String> = None;
                let mut leaf: Option<u64> = None;
                let mut i = 0;
                while i < tokens.len() {
                    if tokens[i] == "--leaf" && i + 1 < tokens.len() {
                        match tokens[i + 1].parse::<u64>() {
                            Ok(id) => leaf = Some(id),
                            Err(_) => {
                                return self.push_notice(
                                    terminal,
                                    Color::Red,
                                    "usage: /fork [name] [--leaf <node_id>]",
                                );
                            }
                        }
                        i += 2;
                    } else if name.is_none() {
                        name = Some(tokens[i].to_owned());
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                self.fork_focused_wal(terminal, name.as_deref(), leaf)
            }
            BuiltinSlashCommand::Compact => {
                let wid = self.session().focused_worker.clone();
                if wid == "main" {
                    if !self.session().persisted || !self.session().meta.active_wal.is_file() {
                        return self.push_notice(
                            terminal,
                            Color::DarkGray,
                            "nothing to compact yet — send a prompt first",
                        );
                    }
                    self.ensure_main_worker_ready(terminal)?;
                }
                if let Some(st) = self.session_mut().workers.get_mut(&wid) {
                    if !st.handle.alive {
                        return self.push_notice(
                            terminal,
                            Color::Yellow,
                            format!("worker `{wid}` is not running — cannot compact"),
                        );
                    }
                    match st.handle.send_compact() {
                        Ok(()) => {
                            st.compacting = true;
                            if st.busy_since.is_none() {
                                st.busy_since = Some(Instant::now());
                            }
                            self.push_notice(
                                terminal,
                                Color::Cyan,
                                format!("🗜 sent `Anix-Control: compact` to `{wid}`"),
                            )
                        }
                        Err(err) => self.push_notice(
                            terminal,
                            Color::Red,
                            format!("compact delivery failed: {err}"),
                        ),
                    }
                } else {
                    self.push_notice(
                        terminal,
                        Color::DarkGray,
                        "nothing to compact yet — send a prompt first",
                    )
                }
            }
            BuiltinSlashCommand::Resume => {
                if !rest.is_empty() {
                    return match self.host.store.find_session(rest) {
                        Some((dir, meta)) => {
                            if meta.id == self.session().meta.id {
                                let cur_id = self.session().meta.id.clone();
                                self.push_notice(
                                    terminal,
                                    Color::DarkGray,
                                    format!("already on session {cur_id}"),
                                )
                            } else {
                                self.switch_session(terminal, dir, meta)
                            }
                        }
                        None => self.push_notice(
                            terminal,
                            Color::Yellow,
                            format!("session `{rest}` not found (run `/resume` to browse)"),
                        ),
                    };
                }
                let all_items = self.host.store.list_all_sessions();
                if all_items.is_empty() {
                    self.push_notice(terminal, Color::DarkGray, "no saved conversations yet")
                } else {
                    let has_cur = all_items.iter().any(|s| s.is_current_project);
                    let mut picker = ResumePicker {
                        tab: if has_cur {
                            ResumeTab::Project
                        } else {
                            ResumeTab::All
                        },
                        all_items,
                        query: String::new(),
                        selected: 0,
                        mode: ResumeMode::Browse,
                        status_msg: None,
                    };
                    picker.clamp_selection();
                    self.overlay = Overlay::Sessions(picker);
                    Ok(())
                }
            }
            BuiltinSlashCommand::Workers => {
                self.overlay = Overlay::Workers { selected: 0 };
                Ok(())
            }
            BuiltinSlashCommand::Spawn => self.cmd_spawn_worker(terminal, rest),
            BuiltinSlashCommand::Send => {
                let mut sp = rest.splitn(2, char::is_whitespace);
                let Some(target) = sp.next().filter(|s| !s.is_empty()) else {
                    return self.push_notice(
                        terminal,
                        Color::Red,
                        "usage: /send <worker_id> <message>",
                    );
                };
                let Some(msg) = sp.next().map(str::trim).filter(|s| !s.is_empty()) else {
                    return self.push_notice(
                        terminal,
                        Color::Red,
                        "usage: /send <worker_id> <message>",
                    );
                };
                if let Some(st) = self.session_mut().workers.get_mut(target) {
                    match st.handle.send_prompt(msg, "user") {
                        Ok(_) => self.push_notice(
                            terminal,
                            Color::Green,
                            format!("✉ delivered message to worker `{target}`"),
                        ),
                        Err(err) => self.push_notice(
                            terminal,
                            Color::Red,
                            format!("failed sending to `{target}`: {err}"),
                        ),
                    }
                } else {
                    self.push_notice(
                        terminal,
                        Color::Red,
                        format!("unknown worker `{target}` (use /workers to inspect)"),
                    )
                }
            }
            BuiltinSlashCommand::Inspect => {
                let Ok(node_id) = rest.parse::<u64>() else {
                    return self.push_notice(terminal, Color::Red, "usage: /inspect <node_id>");
                };
                let (wal_path, leaf) = self.focused_wal_and_leaf();
                match WalGraph::load(&wal_path, leaf) {
                    Ok(graph) => match graph.find_node(node_id) {
                        Some(row) => self.print_wal_node_inspect(terminal, row),
                        None => self.push_notice(
                            terminal,
                            Color::Yellow,
                            format!("node #{node_id} not found in {}", wal_path.display()),
                        ),
                    },
                    Err(err) => {
                        self.push_notice(terminal, Color::Red, format!("failed reading WAL: {err}"))
                    }
                }
            }
            BuiltinSlashCommand::Model => {
                if rest.is_empty() {
                    self.open_model_picker();
                    return Ok(());
                }
                let mut parts = rest.split_whitespace();
                let first = parts.next().unwrap_or("");
                let second = parts.next();
                if first.eq_ignore_ascii_case("refresh") || first.eq_ignore_ascii_case("sync") {
                    self.open_model_picker();
                    self.start_models_refresh(second);
                    return Ok(());
                }
                if first.eq_ignore_ascii_case("effort") {
                    let active_canon = self.focused_canonical_model();
                    let (_, active_effort) = self.focused_model_and_effort();
                    let Some(lvl) = second else {
                        let profile = self.resolve_effort_profile_for_spec(&active_canon);
                        let levels = profile.levels_with_current(active_effort.as_deref());
                        let cur = active_effort.as_deref().unwrap_or("default");
                        let wire = profile.wire_preview(active_effort.as_deref());
                        return self.push_notice(
                            terminal,
                            Color::Gray,
                            format!(
                                "current: {active_canon} (effort: {cur} · wire: {wire} · {})\nusage: /model effort <{}> (customize per-model mapping in ~/.config/anix-tui/models.toml)",
                                profile.source_label,
                                levels.join("|")
                            ),
                        );
                    };
                    let norm = normalize_effort_input(lvl);
                    return self.switch_focused_model(
                        terminal,
                        &active_canon,
                        Some(norm.as_deref()),
                    );
                }
                let effort_override = second.map(normalize_effort_input);
                match effort_override {
                    Some(norm) => self.switch_focused_model(terminal, first, Some(norm.as_deref())),
                    None => self.switch_focused_model(terminal, first, None),
                }
            }
            BuiltinSlashCommand::Agent => {
                if rest.is_empty() {
                    let available = self.host.store.list_available_agents();
                    let names: Vec<String> = available.into_iter().map(|(n, _)| n).collect();
                    let listing = if names.is_empty() {
                        "none in ~/.config/anix/agents/".to_owned()
                    } else {
                        names.join(", ")
                    };
                    return self.push_notice(
                        terminal,
                        Color::Gray,
                        format!("usage: /agent <path|name> (discovered: {listing})"),
                    );
                }
                match self.host.store.resolve_agent_path(Some(rest)) {
                    Ok(path) => {
                        let wid = self.session().focused_worker.clone();
                        self.respawn_worker(
                            terminal,
                            &wid,
                            None,
                            None,
                            None,
                            None,
                            Some(path.clone()),
                            None,
                        )?;
                        self.push_notice(
                            terminal,
                            Color::Cyan,
                            format!("◈ [{wid}] switched agent -> {}", path.display()),
                        )
                    }
                    Err(err) => self.push_notice(terminal, Color::Red, err.to_string()),
                }
            }
            BuiltinSlashCommand::Mode => {
                if rest.is_empty() {
                    let cur = self.session().approvals.policy.as_str();
                    return self.push_notice(
                        terminal,
                        Color::Gray,
                        format!("current mode: {cur} (usage: /mode ask|auto|plan or Shift+Tab)"),
                    );
                }
                match ApprovalPolicy::parse_str(rest) {
                    Ok(p) => {
                        self.set_session_policy(p);
                        self.push_notice(
                            terminal,
                            Color::Cyan,
                            format!("◈ approval mode -> {}", p.as_str()),
                        )
                    }
                    Err(msg) => self.push_notice(terminal, Color::Red, msg),
                }
            }
            BuiltinSlashCommand::New => {
                let prev_session = if self.session().persisted {
                    Some((
                        self.session().meta.id.clone(),
                        self.session().meta.title.clone(),
                    ))
                } else {
                    self.last_cleared_session.clone()
                };
                self.last_cleared_session = prev_session.clone();

                let (prev_acp_profile, next_provider, agent_path, model, policy, always_allowed) = {
                    let sess = self.session();
                    let prev_acp = sess.meta.acp_profile.clone();
                    let next_prov = if let Some(ref prof) = prev_acp {
                        Some(format!("acp:{prof}"))
                    } else {
                        sess.meta
                            .provider
                            .clone()
                            .filter(|p| !p.starts_with("acp:"))
                    };
                    (
                        prev_acp,
                        next_prov,
                        sess.meta.agent_path.clone(),
                        sess.meta.model.clone(),
                        sess.approvals.policy,
                        sess.approvals.always_allowed.clone(),
                    )
                };
                self.shutdown_all_workers();
                self.local_submitted_prompts.clear();
                let (dir, mut meta) =
                    self.host
                        .store
                        .draft_session(agent_path, model, next_provider, policy);
                meta.acp_profile = prev_acp_profile.clone();
                meta.acp_session_id = None;
                let next_sess = SessionRuntime::new(
                    dir,
                    meta,
                    false,
                    "default".into(),
                    "-".into(),
                    256_000,
                    policy,
                    always_allowed,
                    false,
                );
                self.host.replace_active_session(next_sess);
                self.hint_line = None;
                self.pending_bang_context.clear();
                self.refresh_draft_defaults();
                if let Some(ref prof) = prev_acp_profile {
                    let sess = self.session_mut();
                    sess.draft_provider = format!("acp:{prof}");
                    if sess.draft_model == "default" {
                        sess.draft_model = prof.clone();
                    }
                }

                terminal.clear_screen()?;
                if let Some((prev_id, prev_title)) = prev_session {
                    let width = self.term_width(terminal);
                    let title_budget = width.saturating_sub(prev_id.len() + 38).max(12);
                    let title_preview = truncate_single_line(&prev_title, title_budget);
                    let resume_line = Line::from(vec![
                        Span::styled("↺ ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            format!("/resume {prev_id}"),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("  restore previous session ({title_preview})"),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]);
                    self.push_lines(terminal, vec![resume_line])?;
                }
                self.print_banner(terminal, false)?;
                if prev_acp_profile.is_some() {
                    self.spawn_main_worker(terminal)?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn focused_wal_and_leaf(&self) -> (PathBuf, Option<u64>) {
        let sess = self.session();
        if let Some(st) = sess.focused() {
            (st.handle.spec.wal_path.clone(), st.handle.current_leaf)
        } else {
            (sess.meta.active_wal.clone(), sess.meta.active_leaf)
        }
    }

    pub(super) fn fork_focused_wal(
        &mut self,
        terminal: &mut UiTerminal,
        name: Option<&str>,
        leaf: Option<u64>,
    ) -> io::Result<()> {
        if self.live_host_client().is_some() && self.session().persisted {
            let session_id = self.session().meta.id.clone();
            return match self.send_host_command(&ClientCommand::ForkLeaf {
                session_id,
                leaf_id: leaf,
                name: name.map(ToOwned::to_owned),
            }) {
                Ok(()) => self.push_notice(
                    terminal,
                    Color::Green,
                    "⎇ requested host to fork conversation branch",
                ),
                Err(err) => self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed requesting host fork: {err}"),
                ),
            };
        }
        let (src_wal, cur_leaf) = self.focused_wal_and_leaf();
        if !src_wal.is_file() {
            return self.push_notice(
                terminal,
                Color::Yellow,
                "cannot fork: active WAL does not exist yet (send a prompt first)",
            );
        }
        let target_leaf = leaf.or(cur_leaf);
        let dst_wal = self
            .host
            .store
            .next_branch_wal_path(&self.session().session_dir, name);
        match run_anix_fork(&self.host.anix_bin, &src_wal, target_leaf, &dst_wal) {
            Ok(msg) => {
                let wid = self.session().focused_worker.clone();
                self.respawn_worker(
                    terminal,
                    &wid,
                    Some(dst_wal.clone()),
                    Some(None),
                    None,
                    None,
                    None,
                    None,
                )?;
                self.push_notice(
                    terminal,
                    Color::Green,
                    format!(
                        "⎇ forked -> {} {}",
                        dst_wal
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        msg
                    ),
                )
            }
            Err(err) => {
                self.push_notice(terminal, Color::Red, format!("`anix fork` failed: {err}"))
            }
        }
    }

    pub(super) fn cmd_spawn_worker(
        &mut self,
        terminal: &mut UiTerminal,
        rest: &str,
    ) -> io::Result<()> {
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.is_empty() {
            return self.push_notice(
                terminal,
                Color::Red,
                "usage: /spawn [--keep] [--fork [leaf_id]] [--worktree|--copy] <agent> [prompt...]",
            );
        }
        let mut keep_alive = false;
        let mut do_fork = false;
        let mut fork_leaf: Option<u64> = None;
        let mut want_worktree = false;
        let mut want_copy = false;
        let mut idx = 0usize;
        while idx < tokens.len() {
            match tokens[idx] {
                "--keep" => {
                    keep_alive = true;
                    idx += 1;
                }
                "--worktree" | "-w" => {
                    want_worktree = true;
                    idx += 1;
                }
                "--copy" => {
                    want_copy = true;
                    idx += 1;
                }
                "--fork" => {
                    do_fork = true;
                    idx += 1;
                    if idx < tokens.len()
                        && let Ok(lid) = tokens[idx].parse::<u64>()
                    {
                        fork_leaf = Some(lid);
                        idx += 1;
                    }
                }
                _ => break,
            }
        }
        if want_worktree && want_copy {
            return self.push_notice(
                terminal,
                Color::Red,
                "cannot combine `--worktree` and `--copy` (choose one isolation mode)",
            );
        }
        let Some(&agent_spec) = tokens.get(idx) else {
            return self.push_notice(
                terminal,
                Color::Red,
                "usage: /spawn [--keep] [--fork [leaf_id]] [--worktree|--copy] <agent> [prompt...]",
            );
        };
        let prompt = if idx + 1 < tokens.len() {
            Some(tokens[idx + 1..].join(" "))
        } else {
            None
        };

        let agent_path = match self.host.store.resolve_agent_path(Some(agent_spec)) {
            Ok(p) => p,
            Err(err) => return self.push_notice(terminal, Color::Red, err.to_string()),
        };

        self.ensure_main_worker_ready(terminal)?;

        if self.live_host_client().is_some() {
            let session_id = self.session().meta.id.clone();
            return match self.send_host_command(&ClientCommand::SpawnWorker {
                session_id,
                prompt,
                worktree: want_worktree,
                fork: do_fork,
            }) {
                Ok(()) => self.push_notice(
                    terminal,
                    Color::Cyan,
                    "⚡ requested host daemon to spawn worker",
                ),
                Err(err) => self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed requesting host to spawn worker: {err}"),
                ),
            };
        }

        let worker_id = {
            let sess = self.session_mut();
            let id = format!("w{}", sess.next_worker_seq);
            sess.next_worker_seq += 1;
            id
        };
        let session_dir = self.session().session_dir.clone();
        let worker_dir = session_dir.join("workers").join(&worker_id);
        let worker_inbox = worker_dir.join("inbox");
        ensure_maildir(&worker_inbox)?;

        let wal_path = if do_fork {
            let (src_wal, cur_leaf) = self.focused_wal_and_leaf();
            if !src_wal.is_file() {
                return self.push_notice(
                    terminal,
                    Color::Yellow,
                    "cannot --fork: current WAL does not exist yet",
                );
            }
            let dst = worker_dir.join("forked.wal.jsonl");
            if let Err(err) =
                run_anix_fork(&self.host.anix_bin, &src_wal, fork_leaf.or(cur_leaf), &dst)
            {
                return self.push_notice(
                    terminal,
                    Color::Red,
                    format!("`anix fork` for worker failed: {err}"),
                );
            }
            dst
        } else {
            worker_dir.join("worker.wal.jsonl")
        };

        let isolation = if want_worktree {
            let wt_dest = session_dir.join("worktrees").join(&worker_id);
            match create_git_worktree(&self.host.store.cwd, &wt_dest) {
                Ok(iso) => iso,
                Err(err) => return self.push_notice(terminal, Color::Red, err),
            }
        } else if want_copy {
            let cp_dest = session_dir.join("worktrees").join(&worker_id);
            match create_cow_copy(&self.host.store.cwd, &cp_dest, &self.host.store.home_dir) {
                Ok(iso) => iso,
                Err(err) => return self.push_notice(terminal, Color::Red, err),
            }
        } else {
            WorkerIsolation::Shared
        };

        // One-shot prompt workers idle-exit after 2s so `anix --notify` automatically posts back to `main`.
        let idle_timeout_secs = if prompt.is_some() && !keep_alive {
            2
        } else {
            0
        };
        let (meta_model, meta_provider, effort) = {
            let sess = self.session();
            let eff_model = sess.meta.model.as_deref().unwrap_or(&sess.draft_model);
            let eff_provider = sess.meta.provider.as_deref().or_else(|| {
                let p = sess.draft_provider.trim();
                (!p.is_empty() && p != "-").then_some(p)
            });
            let effort = sess.meta.reasoning_effort.clone().or_else(|| {
                self.host
                    .agent_state
                    .effort_for_provider_model(eff_provider, eff_model)
                    .map(ToOwned::to_owned)
            });
            (sess.meta.model.clone(), sess.meta.provider.clone(), effort)
        };
        let mut spec = self.build_worker_spec(
            worker_id.clone(),
            agent_path.clone(),
            wal_path,
            worker_inbox,
            None,
            meta_model,
            meta_provider,
            effort,
            Some(self.main_inbox_dir()),
            idle_timeout_secs,
        );
        spec.cwd = isolation.worker_cwd(&self.host.store.cwd).to_path_buf();

        match self.spawn_or_attach_worker(spec) {
            Ok(mut handle) => {
                if let Some(ref p) = prompt {
                    let _ = handle.send_prompt(p, "main");
                }
                let pid = handle.pid;
                let iso_note = match &isolation {
                    WorkerIsolation::Shared => String::new(),
                    WorkerIsolation::GitWorktree { worktree_root, .. } => {
                        format!(", worktree={}", worktree_root.display())
                    }
                    WorkerIsolation::CowCopy { path } => {
                        format!(", copy={}", path.display())
                    }
                };
                let mut runtime = WorkerRuntime::new(handle);
                runtime.isolation = isolation;
                self.session_mut()
                    .workers
                    .insert(worker_id.clone(), runtime);
                let mode_tag = if idle_timeout_secs > 0 {
                    "auto-notify on completion"
                } else {
                    "persistent"
                };
                self.push_notice(
                    terminal,
                    Color::Cyan,
                    format!(
                        "⚡ spawned worker `{worker_id}` (pid={pid}, {mode_tag}, agent={}{iso_note})",
                        agent_path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default()
                    ),
                )
            }
            Err(err) => {
                let _ = finalize_isolation(&isolation);
                self.push_notice(
                    terminal,
                    Color::Red,
                    format!("failed spawning worker `{worker_id}`: {err}"),
                )
            }
        }
    }

    pub(super) fn print_wal_node_inspect(
        &self,
        terminal: &mut UiTerminal,
        row: &crate::wal_view::WalNodeRow,
    ) -> io::Result<()> {
        let width = self.term_width(terminal);
        let mut lines = vec![Line::from(vec![
            Span::styled(
                format!("─── node #{} ", row.id),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "kind={} parent={} turn={} ts={}",
                    row.kind,
                    row.parent_id
                        .map(|p| format!("#{p}"))
                        .unwrap_or_else(|| "root".into()),
                    row.turn_id
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "-".into()),
                    row.ts
                ),
                Style::default().fg(Color::DarkGray),
            ),
        ])];
        lines.extend(wrap_prefixed_lines(
            &row.full_text,
            "",
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::White),
            width,
        ));
        lines.push(Line::from(Span::styled(
            "───",
            Style::default().fg(Color::DarkGray),
        )));
        self.push_lines(terminal, lines)
    }

    fn ensure_acp_profile_ready(
        &mut self,
        terminal: &mut UiTerminal,
        profile: &str,
    ) -> io::Result<bool> {
        if self.host.acp_bin.is_none() {
            match crate::session::resolve_anix_acp_bin(None) {
                Ok(bin) => self.host.acp_bin = Some(bin),
                Err(err) => {
                    self.push_notice(terminal, Color::Red, format!("✗ {err}"))?;
                    return Ok(false);
                }
            }
        }
        if let Some(ref acp_bin) = self.host.acp_bin {
            match std::process::Command::new(acp_bin)
                .args(["check", profile])
                .output()
            {
                Ok(out) if out.status.success() => {}
                Ok(out) => {
                    let detail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    let msg = if detail.is_empty() {
                        format!("✗ ACP profile `{profile}` is not available on $PATH")
                    } else {
                        format!("✗ {detail}")
                    };
                    self.push_notice(terminal, Color::Red, msg)?;
                    return Ok(false);
                }
                Err(err) => {
                    self.push_notice(
                        terminal,
                        Color::Red,
                        format!("✗ failed running `anix-acp check {profile}`: {err}"),
                    )?;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub(super) fn cmd_hive(&mut self, terminal: &mut UiTerminal, rest: &str) -> io::Result<()> {
        let trimmed = rest.trim();
        let (sub, tail) = match trimmed.split_once(char::is_whitespace) {
            Some((a, b)) => (a.to_ascii_lowercase(), b.trim()),
            None => (trimmed.to_ascii_lowercase(), ""),
        };

        let default_gateway = std::env::var("ANIX_HIVE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp/anix-hive/gateway"));
        let default_peers_dir = default_gateway
            .parent()
            .unwrap_or(default_gateway.as_path())
            .join("peers");

        match sub.as_str() {
            "" | "peers" | "status" => {
                let dir = if !tail.is_empty() {
                    PathBuf::from(tail)
                } else {
                    default_peers_dir.clone()
                };
                let cards = anix_hive::registry::load_peers(None, Some(&dir)).unwrap_or_default();
                let mut lines = vec![Line::from(vec![
                    Span::styled(
                        "◈ Hive Mesh ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "gateway={} · peers_dir={}",
                            default_gateway.display(),
                            dir.display()
                        ),
                        Style::default().fg(Color::DarkGray),
                    ),
                ])];
                if cards.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "  (no local peer cards found; run `anix-agent hive up` or `anix-agent web --hive`)",
                        Style::default().fg(Color::DarkGray),
                    )));
                } else {
                    for c in &cards {
                        let caps = if c.capabilities.is_empty() {
                            "-".to_owned()
                        } else {
                            c.capabilities.join(", ")
                        };
                        lines.push(Line::from(vec![
                            Span::styled(
                                format!("  • {} ", c.id),
                                Style::default().fg(Color::Green),
                            ),
                            Span::styled(
                                format!("[{}] ", c.endpoint.as_str()),
                                Style::default().fg(Color::DarkGray),
                            ),
                            Span::styled(caps, Style::default().fg(Color::White)),
                        ]));
                    }
                }
                lines.push(Line::from(Span::styled(
                    "  usage: /hive peers | /hive resolve <uri> | /hive send <peer://...|cap://...> <msg>",
                    Style::default().fg(Color::DarkGray),
                )));
                self.push_lines(terminal, lines)
            }
            "resolve" => {
                if tail.is_empty() {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "usage: /hive resolve <peer://...|cap://...|swarm://...>",
                    );
                }
                let target = match anix_hive::LogicalTarget::parse(tail) {
                    Ok(t) => t,
                    Err(err) => {
                        return self.push_notice(
                            terminal,
                            Color::Red,
                            format!("✗ /hive resolve: {err}"),
                        );
                    }
                };
                let cards = anix_hive::registry::load_peers(None, Some(&default_peers_dir))
                    .unwrap_or_default();
                let mut router =
                    anix_hive::HiveRouter::new("local-hive", anix_hive::RouterConfig::default());
                for c in cards {
                    router.register_peer(c);
                }
                let meta = anix_hive::RoutingMeta {
                    target: target.clone(),
                    hop_limit: 4,
                    route_path: Vec::new(),
                    budget: None,
                    trace_id: None,
                    attempt: 0,
                    exclude: Vec::new(),
                    idempotency_key: None,
                };
                let ranked = router.rank_candidates(&target, &meta, &[]);
                if ranked.is_empty() {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        format!("no eligible Hive peer found for `{tail}`"),
                    );
                }
                let mut lines = vec![Line::from(Span::styled(
                    format!("◈ Hive resolve `{tail}` ({} candidate(s)):", ranked.len()),
                    Style::default().fg(Color::Cyan),
                ))];
                for (i, c) in ranked.iter().enumerate() {
                    lines.push(Line::from(format!(
                        "  {}. {} ({}) score={:.3}",
                        i + 1,
                        c.peer_id,
                        c.endpoint.as_str(),
                        c.score
                    )));
                }
                self.push_lines(terminal, lines)
            }
            "send" => {
                let Some((target, msg)) = tail.split_once(char::is_whitespace) else {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "usage: /hive send <peer://...|cap://...> <message>",
                    );
                };
                let msg = msg.trim();
                if msg.is_empty() {
                    return self.push_notice(
                        terminal,
                        Color::Yellow,
                        "usage: /hive send <peer://...|cap://...> <message>",
                    );
                }
                match anix_hive::cli::send_via_gateway(
                    &default_gateway,
                    target,
                    msg,
                    true,
                    15,
                    Some("anix-agent-tui"),
                ) {
                    Ok((code, reply)) => {
                        let color = if code == 0 {
                            Color::Green
                        } else {
                            Color::Yellow
                        };
                        let preview = reply.trim();
                        self.push_notice(
                            terminal,
                            color,
                            format!(
                                "◈ Hive reply ({target}, exit={code}): {}",
                                if preview.is_empty() {
                                    "(empty)"
                                } else {
                                    preview
                                }
                            ),
                        )
                    }
                    Err(err) => self.push_notice(
                        terminal,
                        Color::Red,
                        format!("✗ /hive send `{target}` failed: {err}"),
                    ),
                }
            }
            _ => self.push_notice(
                terminal,
                Color::Yellow,
                "usage: /hive [peers | resolve <uri> | send <peer://...|cap://...> <msg>]",
            ),
        }
    }

    pub(super) fn cmd_acp(&mut self, terminal: &mut UiTerminal, rest: &str) -> io::Result<()> {
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.is_empty() {
            let sess = self.session();
            let cur = match (&sess.meta.acp_profile, &sess.meta.acp_session_id) {
                (Some(p), Some(sid)) => format!("acp:{p} (session={sid})"),
                (Some(p), None) => format!("acp:{p} (connecting)"),
                (None, _) => "native anix kernel".to_owned(),
            };
            return self.push_notice(
                terminal,
                Color::Cyan,
                format!(
                    "backend: {cur}\n\
                     usage: /acp <agy|claude|codex|gemini|path.toml|off> [session_id]\n\
                     tip:   /acp load [agy|claude|codex] opens the ACP session picker (Enter runs native session/load; Ctrl+I imports statically)"
                ),
            );
        }

        // `/acp load [profile] [session_id]` convenience form.
        let (profile, resume_id, open_picker) = if tokens[0].eq_ignore_ascii_case("load") {
            match tokens.len() {
                1 => return self.open_acp_load_overlay(terminal, ImportTab::All),
                2 => {
                    if tokens[1].eq_ignore_ascii_case("all") {
                        return self.open_acp_load_overlay(terminal, ImportTab::All);
                    }
                    if let Some(src) = ImportSource::parse_filter(tokens[1]) {
                        let tab = match src {
                            ImportSource::Claude => ImportTab::Claude,
                            ImportSource::Codex => ImportTab::Codex,
                            ImportSource::Antigravity => ImportTab::Antigravity,
                        };
                        return self.open_acp_load_overlay(terminal, tab);
                    }
                    // Treat `/acp load <session_id>` as loading on the active ACP profile (or `agy`).
                    let prof = self.session().meta.acp_profile.as_deref().unwrap_or("agy");
                    (prof.to_owned(), Some(tokens[1].to_owned()), false)
                }
                _ => (tokens[1].to_owned(), Some(tokens[2].to_owned()), false),
            }
        } else if tokens[0].eq_ignore_ascii_case("off") || tokens[0].eq_ignore_ascii_case("anix") {
            {
                let sess = self.session_mut();
                sess.meta.acp_profile = None;
                sess.meta.acp_session_id = None;
                sess.meta.provider = None;
                sess.meta.model = None;
                sess.meta.reasoning_effort = None;
                sess.reset_capabilities_from_meta();
            }
            self.refresh_draft_defaults();
            self.persist_meta_if_materialized();
            self.spawn_main_worker(terminal)?;
            return self.push_notice(
                terminal,
                Color::Green,
                "◈ switched backend -> native `anix` kernel",
            );
        } else {
            let prof = tokens[0].to_owned();
            let rest_arg = match tokens.get(1).copied() {
                None => (None, false),
                Some("--pick") | Some("load") => (None, true),
                Some("--resume") | Some("-r") => (tokens.get(2).map(|s| (*s).to_owned()), false),
                Some(sid) => (Some(sid.to_owned()), false),
            };
            (prof, rest_arg.0, rest_arg.1)
        };

        if open_picker {
            let tab = ImportSource::parse_filter(&profile)
                .map(|src| match src {
                    ImportSource::Claude => ImportTab::Claude,
                    ImportSource::Codex => ImportTab::Codex,
                    ImportSource::Antigravity => ImportTab::Antigravity,
                })
                .unwrap_or(ImportTab::All);
            return self.open_acp_load_overlay(terminal, tab);
        }

        if !self.ensure_acp_profile_ready(terminal, &profile)? {
            return Ok(());
        }

        if let Some(sid) = resume_id {
            return self.open_acp_resumed_session(terminal, &profile, &sid, None);
        }

        {
            let sess = self.session_mut();
            sess.meta.acp_profile = Some(profile.clone());
            sess.meta.acp_session_id = None;
            sess.meta.provider = Some(format!("acp:{profile}"));
            sess.meta.model = None;
            sess.meta.reasoning_effort = None;
            sess.reset_capabilities_from_meta();
            sess.acp_replay_pending = false;
            sess.draft_provider = format!("acp:{profile}");
            sess.draft_model = profile.clone();
        }
        self.persist_meta_if_materialized();
        self.spawn_main_worker(terminal)?;
        self.push_notice(
            terminal,
            Color::Cyan,
            format!("◈ switched backend -> ACP `{profile}` (via anix-acp bridge)"),
        )
    }

    /// Create a persisted `anix-tui` session backed by `anix-acp bridge --resume-session <sid>`
    /// so the target ACP server natively loads & replays the existing conversation (`session/load`).
    pub(super) fn open_acp_resumed_session(
        &mut self,
        terminal: &mut UiTerminal,
        profile: &str,
        session_id: &str,
        title_hint: Option<&str>,
    ) -> io::Result<()> {
        if !self.ensure_acp_profile_ready(terminal, profile)? {
            return Ok(());
        }
        let mut resolved_sid = session_id.trim().to_owned();
        let mut resolved_title = title_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        // Allow typing a unique session-ID prefix (e.g. `/acp load agy ab74856c`) and resolve
        // it to the full native UUID discovered on disk.
        if let Some(src) = ImportSource::parse_filter(profile) {
            let discovered =
                discover_all_sessions(&self.host.store.home_dir, &self.host.store.cwd, Some(src));
            if let Some(exact) = discovered.iter().find(|s| s.id == resolved_sid) {
                if resolved_title.is_none() {
                    resolved_title = Some(exact.title.clone());
                }
            } else {
                let q = resolved_sid.to_ascii_lowercase();
                let matches: Vec<&ExternalSessionSummary> = discovered
                    .iter()
                    .filter(|s| s.id.to_ascii_lowercase().starts_with(&q))
                    .collect();
                if matches.len() == 1 {
                    resolved_sid = matches[0].id.clone();
                    if resolved_title.is_none() {
                        resolved_title = Some(matches[0].title.clone());
                    }
                }
            }
        }
        // Q11 dedup: if an existing ACP session in this project already tracks `(profile, resolved_sid)`,
        // switch directly to it instead of creating a duplicate session directory.
        if let Some((existing_dir, existing_meta)) =
            self.host.store.find_acp_session(profile, &resolved_sid)
        {
            self.push_notice(
                terminal,
                Color::Cyan,
                format!(
                    "◈ resuming existing ACP `{profile}` session `{}` ({})",
                    existing_meta.id, resolved_sid
                ),
            )?;
            return self.switch_session(terminal, existing_dir, existing_meta);
        }

        let (new_dir, mut new_meta) = self.host.store.create_session(
            self.session().meta.agent_path.clone(),
            None,
            Some(format!("acp:{profile}")),
            self.session().approvals.policy,
        )?;
        let display_title = resolved_title.as_deref().unwrap_or(&resolved_sid);
        new_meta.acp_profile = Some(profile.to_owned());
        new_meta.acp_session_id = Some(resolved_sid.clone());
        new_meta.provider = Some(format!("acp:{profile}"));
        new_meta.model = None;
        new_meta.title = format!("[acp:{profile}] {display_title}");
        new_meta.updated_at = now_rfc3339();
        save_session_meta(&new_dir, &new_meta)?;

        self.push_notice(
            terminal,
            Color::Cyan,
            format!("◈ loading native ACP `{profile}` session `{resolved_sid}` via session/load…"),
        )?;
        self.switch_session(terminal, new_dir, new_meta)
    }

    pub(super) fn load_external_via_acp(
        &mut self,
        terminal: &mut UiTerminal,
        summary: &ExternalSessionSummary,
    ) -> io::Result<()> {
        let profile = summary.source.acp_profile();
        self.open_acp_resumed_session(terminal, profile, &summary.id, Some(&summary.title))
    }

    pub(super) fn cmd_import_session(
        &mut self,
        terminal: &mut UiTerminal,
        raw_arg: &str,
    ) -> io::Result<()> {
        let arg = raw_arg.trim();
        if arg.is_empty() || arg.eq_ignore_ascii_case("all") {
            return self.open_import_overlay(terminal, ImportTab::All);
        }
        if let Some(src) = ImportSource::parse_filter(arg) {
            let tab = match src {
                ImportSource::Claude => ImportTab::Claude,
                ImportSource::Codex => ImportTab::Codex,
                ImportSource::Antigravity => ImportTab::Antigravity,
            };
            return self.open_import_overlay(terminal, tab);
        }

        // Direct path import (`/import /path/to/transcript.jsonl`).
        let expanded = if let Some(after) = arg.strip_prefix("~/") {
            self.host.store.home_dir.join(after)
        } else {
            let p = PathBuf::from(arg);
            if p.is_absolute() {
                p
            } else {
                self.host.store.cwd.join(p)
            }
        };
        if expanded.is_file() {
            return self.import_from_path(terminal, &expanded, None);
        }

        // Otherwise open picker pre-filtered with the argument as a search query.
        self.open_import_overlay(terminal, ImportTab::All)?;
        if let Overlay::Import(ref mut picker) = self.overlay {
            picker.query = arg.to_owned();
            picker.selected = 0;
            picker.clamp_selection();
        }
        Ok(())
    }

    pub(super) fn import_from_path(
        &mut self,
        terminal: &mut UiTerminal,
        path: &std::path::Path,
        hint: Option<ImportSource>,
    ) -> io::Result<()> {
        let conv = match load_external_session(path, hint) {
            Ok(c) => c,
            Err(err) => {
                return self.push_notice(terminal, Color::Red, format!("✗ import failed: {err}"));
            }
        };

        // Q11 dedup: if this external session was already statically imported into this project,
        // switch directly to the existing session instead of creating duplicate copies.
        if !conv.original_id.trim().is_empty()
            && let Some((existing_dir, existing_meta)) =
                self.host.store.find_imported_session(&conv.original_id)
        {
            self.push_notice(
                terminal,
                Color::Cyan,
                format!(
                    "◈ switched to already-imported {} session `{}` ({})",
                    conv.source.label(),
                    existing_meta.id,
                    existing_meta.title
                ),
            )?;
            return self.switch_session(terminal, existing_dir, existing_meta);
        }

        // Q12 guard: static `/import` creates a native `anix` session, so NEVER inherit ACP-only
        // `model` / `provider` (e.g. `gemini-4-neon` from `acp:agy`).
        let (agent_path, model, provider, policy) = {
            let sess = self.session();
            let is_acp_source = sess.meta.acp_profile.is_some()
                || sess
                    .meta
                    .provider
                    .as_deref()
                    .is_some_and(|p| p.starts_with("acp:"));
            (
                sess.meta.agent_path.clone(),
                if is_acp_source {
                    None
                } else {
                    sess.meta.model.clone()
                },
                if is_acp_source {
                    None
                } else {
                    sess.meta.provider.clone()
                },
                sess.approvals.policy,
            )
        };
        let base_prompt = std::fs::read_to_string(&agent_path)
            .map(|raw| strip_frontmatter(&raw).to_owned())
            .unwrap_or_default();
        let (new_dir, mut new_meta) = self
            .host
            .store
            .create_session(agent_path, model, provider, policy)?;
        let wal_path = new_meta.active_wal.clone();
        let shell_name = self.host.base_shell.as_deref().unwrap_or("msh");

        let leaf_id = match write_imported_wal(
            &wal_path,
            &new_meta.id,
            &base_prompt,
            &self.host.store.cwd,
            &anix_hooks_pre_context_dir(),
            shell_name,
            &conv,
            &self.host.anix_bin,
        ) {
            Ok(leaf) => leaf,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&new_dir);
                return self.push_notice(terminal, Color::Red, format!("✗ import failed: {err}"));
            }
        };

        new_meta.title = format!("[{}] {}", conv.source.badge(), conv.title);
        new_meta.import_source = Some(conv.source.badge().to_owned());
        if !conv.original_id.trim().is_empty() {
            new_meta.external_session_id = Some(conv.original_id.clone());
        }
        new_meta.active_leaf = Some(leaf_id);
        new_meta.updated_at = now_rfc3339();
        save_session_meta(&new_dir, &new_meta)?;

        let orig_cwd_note = conv
            .original_cwd
            .as_deref()
            .map(|c| format!(" · orig cwd: {c}"))
            .unwrap_or_default();
        self.push_notice(
            terminal,
            Color::Green,
            format!(
                "⇣ imported {} session ({} turns · anix fsck ok{orig_cwd_note})",
                conv.source.label(),
                conv.turns.len(),
            ),
        )?;
        self.switch_session(terminal, new_dir, new_meta)
    }

    pub(super) fn edit_path_in_external_editor(
        &mut self,
        terminal: &mut UiTerminal,
        path: &std::path::Path,
        starter: Option<&str>,
    ) -> io::Result<Result<String, String>> {
        let editor = std::env::var("VISUAL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("EDITOR")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| crate::platform::default_editor().to_owned());

        if !path.exists() {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, starter.unwrap_or(""))?;
        }

        self.reader_paused.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(75));
        let _ = terminal.clear_viewport_for_external();
        let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();

        let status = crate::platform::run_external_editor(&editor, path);

        clear_tty_flusho();
        let _ = enable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), EnableBracketedPaste);
        terminal.resync_after_external();
        self.reader_paused.store(false, Ordering::Release);

        Ok(match status {
            Ok(st) if st.success() => Ok(editor),
            Ok(st) => Err(format!("`{editor}` exited with status {st}")),
            Err(err) => Err(format!("failed launching `{editor}`: {err}")),
        })
    }

    pub(super) fn open_in_external_editor(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        let editor = std::env::var("VISUAL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("EDITOR")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| crate::platform::default_editor().to_owned());

        let tmp_path = std::env::temp_dir().join(format!(
            "anix-edit-{}.md",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            let mut f = crate::platform::open_private_file(&mut opts, &tmp_path)?;
            f.write_all(self.input.expanded_text().as_bytes())?;
            f.flush()?;
        }

        // Pause crossterm reader thread so `$EDITOR` has exclusive ownership of stdin/TTY.
        self.reader_paused.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(75));
        let _ = terminal.clear_viewport_for_external();
        let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();

        let status = crate::platform::run_external_editor(&editor, &tmp_path);

        clear_tty_flusho();
        let _ = enable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), EnableBracketedPaste);
        terminal.resync_after_external();
        self.reader_paused.store(false, Ordering::Release);

        match status {
            Ok(st) if st.success() => {
                if let Ok(edited) = std::fs::read_to_string(&tmp_path) {
                    let trimmed = edited.trim_end_matches('\n').to_owned();
                    self.input.set_text(trimmed);
                    self.hint_line = Some(format!("loaded prompt from `{editor}`"));
                }
            }
            Ok(st) => {
                self.hint_line = Some(format!(
                    "`{editor}` exited with code {}",
                    st.code().unwrap_or(1)
                ));
            }
            Err(err) => {
                self.hint_line = Some(format!("failed launching `{editor}`: {err}"));
            }
        }
        let _ = std::fs::remove_file(&tmp_path);
        Ok(())
    }

    pub(super) fn suspend_to_shell(&mut self, terminal: &mut UiTerminal) -> io::Result<()> {
        if !crate::platform::supports_job_suspend() {
            self.hint_line = Some("Ctrl+Z shell suspend is only supported on Unix".into());
            return Ok(());
        }
        self.reader_paused.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(75));
        let _ = terminal.clear_viewport_for_external();
        let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();

        crate::platform::suspend_self_to_shell();

        clear_tty_flusho();
        let _ = enable_raw_mode();
        let _ = crossterm::execute!(io::stdout(), EnableBracketedPaste);
        terminal.resync_after_external();
        self.reader_paused.store(false, Ordering::Release);
        self.hint_line = Some("resumed from background".into());
        Ok(())
    }

    pub(super) fn execute_custom_slash_entry(
        &mut self,
        terminal: &mut UiTerminal,
        entry: &CustomSlashEntry,
        args: &str,
    ) -> io::Result<()> {
        match &entry.kind {
            CustomSlashKind::Command(path) => {
                let raw = match std::fs::read_to_string(path) {
                    Ok(s) => s,
                    Err(err) => {
                        return self.push_notice(
                            terminal,
                            Color::Red,
                            format!("failed reading command `{}`: {err}", path.display()),
                        );
                    }
                };
                let body = strip_frontmatter(&raw).trim();
                let expanded = if body.contains("$ARGUMENTS") {
                    body.replace("$ARGUMENTS", args)
                } else if !args.is_empty() {
                    format!("{body}\n\n{args}")
                } else {
                    body.to_owned()
                };
                self.push_notice(
                    terminal,
                    Color::Cyan,
                    format!(
                        "⎿ running custom command {} ({})",
                        entry.slash_name, entry.source_tag
                    ),
                )?;
                self.submit_user_input(terminal, expanded.clone(), expanded, Vec::new())
            }
            CustomSlashKind::Skill(skill_md) => {
                let prompt = if args.is_empty() {
                    format!(
                        "Read and follow the skill instructions at `{}`.",
                        skill_md.display()
                    )
                } else {
                    format!(
                        "Read and follow the skill instructions at `{}` for this task:\n\n{args}",
                        skill_md.display()
                    )
                };
                self.push_notice(
                    terminal,
                    Color::Cyan,
                    format!(
                        "⎿ invoking skill {} ({})",
                        entry.slash_name,
                        skill_md.display()
                    ),
                )?;
                self.submit_user_input(terminal, prompt.clone(), prompt, Vec::new())
            }
        }
    }

    pub(super) fn print_context_grid(&self, terminal: &mut UiTerminal) -> io::Result<()> {
        let sess = self.session();
        if let Some(ref acp_prof) = sess.meta.acp_profile {
            let model = self.focused_canonical_model();
            let st = sess.focused();
            let ctx = st.and_then(|w| w.handle.context);
            let session_usage = st.map(|w| w.handle.session_usage);
            let width = self.term_width(terminal);
            let out = build_acp_context_map(
                acp_prof,
                &model,
                sess.meta.acp_session_id.as_deref(),
                ctx,
                session_usage.as_ref(),
                width,
            );
            return self.push_lines(terminal, out);
        }
        let (wal_path, leaf) = self.focused_wal_and_leaf();
        let model = self.focused_canonical_model();
        let prov = self.focused_provider();
        let (raw_model, effort) = self.focused_model_and_effort();
        let st = sess.focused();
        let (max_tokens, reported_tokens, session_usage, reported_cost) = match st {
            Some(w) => {
                let (max_t, rep_t) = match w.handle.context.as_ref() {
                    Some(c) => (u64::from(c.max_tokens), Some(c.tokens)),
                    None => (u64::from(sess.draft_max_tokens), None),
                };
                (
                    max_t,
                    rep_t,
                    Some(w.handle.session_usage),
                    w.handle.session_cost_usd,
                )
            }
            None => (u64::from(sess.draft_max_tokens), Some(0), None, None),
        };

        let ctx_source = resolve_context_window(
            &self.host.models_file,
            &self.host.models_cache,
            prov.as_deref(),
            &raw_model,
        )
        .filter(|w| u64::from(w.tokens) == max_tokens)
        .map(|w| w.source);

        let turns_slice = st.map(|w| w.turn_usage_log.as_slice()).unwrap_or(&[]);
        let cost_bd = evaluate_session_cost(
            turns_slice,
            reported_cost,
            &self.host.models_file,
            &self.host.models_cache,
            prov.as_deref(),
            &raw_model,
            session_usage.as_ref(),
            &self.host.agent_config.currency,
            &self.host.agent_config.fx_rates,
        );

        let bd: ContextBreakdown =
            analyze_wal_context(&wal_path, leaf, max_tokens, reported_tokens);
        let width = self.term_width(terminal);
        let out = build_context_memory_map(
            &bd,
            &model,
            effort.as_deref(),
            leaf,
            ctx_source,
            session_usage.as_ref(),
            cost_bd,
            self.custom_commands.len(),
            width,
        );
        self.push_lines(terminal, out)
    }
}

fn build_acp_context_map(
    profile: &str,
    model: &str,
    acp_session_id: Option<&str>,
    ctx: Option<anix_proto::trace::ContextWatermark>,
    session_usage: Option<&anix_proto::provider::TokenUsage>,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let bar_w = width.saturating_sub(30).clamp(24, 48);
    let compact_col = ((bar_w * 4) / 5).min(bar_w.saturating_sub(1));

    let (used, max_tokens, has_live) = match ctx {
        Some(c) if c.max_tokens > 0 => (c.tokens, u64::from(c.max_tokens), true),
        _ => (0, 0, false),
    };
    let pct_total = if has_live {
        ((used as f64 / max_tokens as f64) * 100.0).min(100.0)
    } else {
        0.0
    };
    let pct_color = if pct_total >= 85.0 {
        Color::Red
    } else if pct_total >= 70.0 {
        Color::Yellow
    } else {
        Color::Cyan
    };

    out.push(Line::from(vec![
        Span::styled(
            "◈ ACP Context Memory Map  ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(model.to_owned(), Style::default().fg(Color::White)),
        Span::styled(
            format!("  (profile: {profile})"),
            Style::default().fg(Color::DarkGray),
        ),
    ]));

    if has_live {
        let filled = if used > 0 {
            (((used as f64 / max_tokens as f64) * bar_w as f64).round() as usize).clamp(1, bar_w)
        } else {
            0
        };
        let mut bar_spans = vec![Span::styled("  [", Style::default().fg(Color::DarkGray))];
        for i in 0..bar_w {
            if i < filled {
                bar_spans.push(Span::styled("█", Style::default().fg(pct_color)));
            } else if i == compact_col {
                bar_spans.push(Span::styled(
                    "│",
                    Style::default().fg(if pct_total >= 80.0 {
                        Color::Red
                    } else {
                        Color::Yellow
                    }),
                ));
            } else {
                bar_spans.push(Span::styled("·", Style::default().fg(Color::DarkGray)));
            }
        }
        bar_spans.push(Span::styled("]  ", Style::default().fg(Color::DarkGray)));
        bar_spans.push(Span::styled(
            format!("{pct_total:.1}%"),
            Style::default().fg(pct_color).add_modifier(Modifier::BOLD),
        ));
        bar_spans.push(Span::styled(
            format!("  ({} / {})", fmt_k(used), fmt_k(max_tokens)),
            Style::default().fg(Color::Gray),
        ));
        out.push(Line::from(bar_spans));

        let free = max_tokens.saturating_sub(used);
        out.push(Line::from(vec![
            Span::styled("  free headroom: ", Style::default().fg(Color::DarkGray)),
            Span::styled(fmt_k(free), Style::default().fg(Color::Gray)),
            Span::styled(
                "  · context managed externally by ACP server (use /compact to summarize)",
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    } else {
        out.push(Line::from(Span::styled(
            "  waiting for first turn `usage_update` from ACP server...",
            Style::default().fg(Color::DarkGray),
        )));
    }

    if let Some(sid) = acp_session_id {
        out.push(Line::from(vec![
            Span::styled("  acp session:   ", Style::default().fg(Color::DarkGray)),
            Span::styled(sid.to_owned(), Style::default().fg(Color::Gray)),
        ]));
    }

    if let Some(u) = session_usage
        && (u.input_tokens > 0 || u.output_tokens > 0)
    {
        let cache_raw = u.cached();
        let cache_part = if u.input_tokens > 0 && cache_raw > 0 {
            let pct = ((cache_raw * 100) / u.input_tokens).min(100);
            format!(" (cache {pct}%)")
        } else {
            String::new()
        };
        let reason_part = u
            .reasoning_tokens
            .filter(|&r| r > 0)
            .map(|r| format!(" · thought {}", fmt_k(r)))
            .unwrap_or_default();
        out.push(Line::from(vec![
            Span::styled("  telemetry:     ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "in {}{} · out {}{}",
                    fmt_k(u.input_tokens),
                    cache_part,
                    fmt_k(u.output_tokens),
                    reason_part
                ),
                Style::default().fg(Color::Gray),
            ),
        ]));
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn build_context_memory_map(
    bd: &ContextBreakdown,
    model: &str,
    effort: Option<&str>,
    leaf: Option<u64>,
    ctx_source: Option<&str>,
    session_usage: Option<&anix_proto::provider::TokenUsage>,
    cost_bd: Option<CostBreakdown>,
    custom_cmd_count: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let max_f = bd.max_tokens.max(1) as f64;
    let pct_total = ((bd.total_tokens as f64 / max_f) * 100.0).min(100.0);
    let free_tokens = bd.max_tokens.saturating_sub(bd.total_tokens);
    let pct_color = if pct_total >= 85.0 {
        Color::Red
    } else if pct_total >= 70.0 {
        Color::Yellow
    } else {
        Color::Cyan
    };

    // Segmented `htop`-style horizontal memory meter with an 80% auto-compact watermark tick.
    let bar_w = width.saturating_sub(30).clamp(24, 48);
    let compact_col = ((bar_w * 4) / 5).min(bar_w.saturating_sub(1));
    let segments: &[(&str, u64, Color, String)] = &[
        (
            "system / hooks",
            bd.system_tokens,
            Color::Magenta,
            "frozen prefix".into(),
        ),
        (
            "user prompts",
            bd.user_tokens,
            Color::Cyan,
            format!("{} msgs", bd.message_count),
        ),
        (
            "assistant",
            bd.assistant_tokens,
            Color::Green,
            String::new(),
        ),
        (
            "tool outputs",
            bd.tool_tokens,
            Color::Yellow,
            format!("{} calls", bd.tool_count),
        ),
        (
            "folded turns",
            bd.fold_tokens,
            Color::Blue,
            format!("{} folds (aclr)", bd.fold_count),
        ),
    ];

    let mut bar_cells: Vec<(&'static str, Color)> = Vec::with_capacity(bar_w);
    for &(_, tok, color, _) in segments {
        if tok == 0 || bar_cells.len() >= bar_w {
            continue;
        }
        let n = (((tok as f64 / max_f) * bar_w as f64).round() as usize).max(1);
        for _ in 0..n {
            if bar_cells.len() >= bar_w {
                break;
            }
            bar_cells.push(("█", color));
        }
    }
    while bar_cells.len() < bar_w {
        bar_cells.push(("·", Color::DarkGray));
    }
    if bar_cells[compact_col].0 == "·" {
        bar_cells[compact_col] = (
            "│",
            if pct_total >= 80.0 {
                Color::Red
            } else {
                Color::Yellow
            },
        );
    }

    let mut header_spans = vec![
        Span::styled(
            "◈ Context Memory Map  ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            model.to_owned(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(eff) = effort.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default")) {
        header_spans.push(Span::styled(
            format!(" ({eff})"),
            Style::default().fg(Color::Magenta),
        ));
    }
    header_spans.push(Span::styled(
        match leaf {
            Some(l) => format!("  ·  leaf #{l}"),
            None => "  ·  fresh".into(),
        },
        Style::default().fg(Color::DarkGray),
    ));

    let mut bar_spans = vec![
        Span::raw("  "),
        Span::styled("[", Style::default().fg(Color::DarkGray)),
    ];
    for (glyph, color) in bar_cells {
        bar_spans.push(Span::styled(glyph, Style::default().fg(color)));
    }
    bar_spans.push(Span::styled("]", Style::default().fg(Color::DarkGray)));
    bar_spans.push(Span::styled(
        format!("  {pct_total:>5.1}%"),
        Style::default().fg(pct_color).add_modifier(Modifier::BOLD),
    ));
    let max_label = match ctx_source {
        Some(src) => format!("{} ({src})", fmt_k(bd.max_tokens)),
        None => fmt_k(bd.max_tokens),
    };
    bar_spans.push(Span::styled(
        format!("  {} / {max_label}", fmt_k(bd.total_tokens)),
        Style::default().fg(Color::Gray),
    ));

    let marker_pad = " ".repeat(3 + compact_col);
    let marker_line = Line::from(Span::styled(
        format!("{marker_pad}▲ 80% compact"),
        Style::default().fg(Color::DarkGray),
    ));

    let mini_bar = |tok: u64, color: Color| -> Vec<Span<'static>> {
        let slots = 12usize;
        let filled = if tok == 0 {
            0
        } else {
            (((tok as f64 / max_f) * slots as f64).round() as usize).min(slots)
        };
        let mut s = Vec::with_capacity(2);
        if tok > 0 && filled == 0 {
            s.push(Span::styled("▏", Style::default().fg(color)));
            s.push(Span::styled(
                "░".repeat(slots - 1),
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            if filled > 0 {
                s.push(Span::styled("█".repeat(filled), Style::default().fg(color)));
            }
            if filled < slots {
                s.push(Span::styled(
                    "░".repeat(slots - filled),
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }
        s
    };

    let mut out = vec![
        Line::from(header_spans),
        Line::from(bar_spans),
        marker_line,
        Line::default(),
        Line::from(Span::styled(
            "  SEGMENT          TOKENS    SHARE   ALLOC",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    for &(label, tok, color, ref note) in segments {
        let share = (tok as f64 / max_f) * 100.0;
        let mut spans = vec![
            Span::raw("  "),
            Span::styled("▪ ", Style::default().fg(color)),
            Span::styled(format!("{label:<14}"), Style::default().fg(Color::White)),
            Span::styled(
                format!("{:>7}   ", fmt_k(tok)),
                Style::default().fg(if tok > 0 {
                    Color::White
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled(
                format!("{share:>5.1}%   "),
                Style::default().fg(Color::Gray),
            ),
        ];
        spans.extend(mini_bar(tok, color));
        if !note.is_empty() {
            spans.push(Span::styled(
                format!("  {note}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        out.push(Line::from(spans));
    }

    let rule_w = width.saturating_sub(4).clamp(40, 62);
    out.push(Line::from(Span::styled(
        format!("  {}", "─".repeat(rule_w)),
        Style::default().fg(Color::DarkGray),
    )));

    let free_share = (free_tokens as f64 / max_f) * 100.0;
    let mut free_spans = vec![
        Span::raw("  "),
        Span::styled("▫ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{:<14}", "free headroom"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{:>7}   ", fmt_k(free_tokens)),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{free_share:>5.1}%   "),
            Style::default().fg(Color::DarkGray),
        ),
    ];
    free_spans.extend(mini_bar(free_tokens, Color::Gray));
    free_spans.push(Span::styled(
        "  available",
        Style::default().fg(Color::DarkGray),
    ));
    out.push(Line::from(free_spans));

    // Runtime telemetry footer (session I/O, prompt cache hit rate, reasoning tokens, skills).
    let mut tel = vec![Span::styled(
        "  telemetry: ",
        Style::default().fg(Color::DarkGray),
    )];
    if let Some(u) = session_usage
        && (u.input_tokens > 0 || u.output_tokens > 0)
    {
        let cache_raw = u.cached();
        let cache_part = if u.input_tokens > 0 && cache_raw > 0 {
            let pct = ((cache_raw * 100) / u.input_tokens).min(100);
            format!(" (cache {pct}%)")
        } else {
            String::new()
        };
        tel.push(Span::styled(
            format!(
                "in {}{cache_part} · out {}",
                fmt_k(u.input_tokens),
                fmt_k(u.output_tokens)
            ),
            Style::default().fg(Color::Gray),
        ));
        let reason_raw = u.reasoning();
        if reason_raw > 0 {
            tel.push(Span::styled(
                format!(" · reasoning {}", fmt_k(reason_raw)),
                Style::default().fg(Color::Magenta),
            ));
        }
        tel.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
    }
    tel.push(Span::styled(
        format!("cmds/skills {custom_cmd_count}"),
        Style::default().fg(Color::Gray),
    ));
    out.push(Line::default());
    out.push(Line::from(tel));
    if let Some(cb) = cost_bd {
        let total_s = if cb.estimated {
            format!("~{}", format_money(cb.total, &cb.currency))
        } else {
            format_money(cb.total, &cb.currency)
        };
        let mut parts: Vec<String> = vec![cb.source.to_owned()];
        if let Some(ref rule) = cb.active_rule {
            parts.push(rule.clone());
        }
        if let Some(v) = cb.uncached {
            parts.push(format!("in {}", format_money(v, &cb.currency)));
        }
        if let Some(v) = cb.cache_read {
            parts.push(format!("cache_r {}", format_money(v, &cb.currency)));
        }
        if let Some(v) = cb.cache_write {
            parts.push(format!("cache_w {}", format_money(v, &cb.currency)));
        }
        if let Some(v) = cb.output {
            parts.push(format!("out {}", format_money(v, &cb.currency)));
        }
        if let Some(v) = cb.per_call {
            parts.push(format!("calls {}", format_money(v, &cb.currency)));
        }
        out.push(Line::from(vec![
            Span::styled("  cost:      ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                total_s,
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  ({})", parts.join(" · ")),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    out.push(Line::default());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_memory_map_renders_unix_meter_and_telemetry_without_waffle_grid() {
        let bd = ContextBreakdown {
            system_tokens: 8_400,
            user_tokens: 6_200,
            assistant_tokens: 18_000,
            tool_tokens: 38_500,
            fold_tokens: 1_500,
            total_tokens: 72_600,
            max_tokens: 200_000,
            message_count: 12,
            tool_count: 24,
            fold_count: 3,
        };
        let usage = anix_proto::provider::TokenUsage {
            input_tokens: 142_000,
            output_tokens: 19_300,
            cached_tokens: Some(119_280),
            cache_write_tokens: None,
            reasoning_tokens: Some(6_400),
            cost: None,
        };
        let cost = CostBreakdown {
            total: 0.036,
            currency: "USD".into(),
            estimated: false,
            source: "models.toml",
            uncached: Some(0.0061),
            cache_read: Some(0.0083),
            cache_write: None,
            output: Some(0.0212),
            per_call: None,
            active_rule: None,
        };
        let lines = build_context_memory_map(
            &bd,
            "deepseek-v4.1",
            Some("xhigh"),
            Some(14),
            Some("models.toml"),
            Some(&usage),
            Some(cost),
            18,
            88,
        );
        let rendered: String = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Context Memory Map"));
        assert!(rendered.contains("deepseek-v4.1 (xhigh)"));
        assert!(rendered.contains("leaf #14"));
        assert!(rendered.contains("200.0k (models.toml)"));
        assert!(rendered.contains("80% compact"));
        assert!(rendered.contains("frozen prefix"));
        assert!(rendered.contains("3 folds (aclr)"));
        assert!(rendered.contains("cache 84%"));
        assert!(rendered.contains("reasoning 6.4k"));
        assert!(rendered.contains("$0.036"));
        assert!(rendered.contains("cache_r $0.0083"));
        assert!(!rendered.contains('⛁'));
        assert!(!rendered.contains('⛶'));
    }
}
