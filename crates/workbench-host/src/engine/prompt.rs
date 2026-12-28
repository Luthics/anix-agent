//! Authoritative prompt submission with daemon-stamped [`PromptOrigin`] semantics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use workbench_core::bots::{
    ANIX_BOT_RUNTIME_CTX_ID, ANIX_BOT_RUNTIME_CTX_VERSION, BotExportScope, BotStore,
    build_bot_identity_context, build_bot_runtime_contract_prompt, build_bot_state_context,
};
use workbench_core::inflight::{
    InflightResumeCarry, InflightTurnRecord, save_inflight_turn,
};
use workbench_core::peer_store::PeerStore;
use workbench_core::plugins::{
    InstalledPlugin, build_plugins_catalog_context, discover_plugins, resolve_contained_plugin_path,
};
use workbench_core::session::{CustomSlashEntry, CustomSlashKind, now_rfc3339};
use workbench_core::workbench::NoticeSeverity;
use workbench_proto::{
    ANIX_PLATFORM_CTX_ID, ANIX_PLATFORM_CTX_PROMPT, ANIX_PLATFORM_CTX_VERSION, ANIX_PLUGINS_CTX_ID,
    PromptDelivery, PromptOrigin, ServerEvent, TimelineMedia, apply_incremental_context,
    context_content_hash, extract_at_mentions, format_context_ref, format_model_prompt,
    prepend_context_blocks, strip_frontmatter, wrap_visual_ui_prompt,
};

use super::{WorkbenchEngine, ensure_main_worker_ready_locked, truncate_line};

/// Structured prompt submission passed into [`WorkbenchEngine::submit_prompt`] together with
/// a daemon-authenticated [`PromptOrigin`].
#[derive(Debug, Clone)]
pub struct PromptSubmission {
    pub session_id: String,
    pub worker_id: Option<String>,
    pub text: String,
    pub media_ids: Vec<String>,
    pub local_media: Vec<(String, PathBuf)>,
    pub delivery: PromptDelivery,
    /// Optional explicit `Anix-Message-Id` for Layer 1 WAL crash-dedup and idempotent retries.
    pub message_id: Option<String>,
    /// Optional client preference for Anix Live UI (`:::ui`) auto-injection on human root sessions.
    pub visual_ui: Option<bool>,
}

/// Delivery metadata returned by [`WorkbenchEngine::submit_prompt_tracked`] so synchronous
/// waiters and SSE streamers can track the exact queued message through completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSubmitOutcome {
    pub message_id: String,
    pub worker_id: String,
    pub queued: bool,
    /// True when this submission matched a recently accepted `client_message_id` and was
    /// atomically deduplicated without delivering a duplicate turn to the worker/timeline.
    pub deduplicated: bool,
}

impl WorkbenchEngine {
    /// Submit a prompt to a session with an authoritative daemon-stamped [`PromptOrigin`].
    ///
    /// Only `PromptOrigin::Human` alters host focus, advances `read_seq`, auto-titles `"New session"`,
    /// or expands custom `/slash` commands/skills. Non-human origins (`Agent` / `Subagent`) deliver
    /// cleanly in the background with structured low-authority framing and Maildir `Anix-From` provenance.
    pub fn submit_prompt(
        &self,
        submission: PromptSubmission,
        origin: PromptOrigin,
    ) -> Result<(), String> {
        self.submit_prompt_tracked(submission, origin).map(|_| ())
    }

    /// Submit a prompt and return its assigned Maildir `message_id`, target `worker_id`, and
    /// whether it was deferred behind an active turn in `queued_prompts`.
    pub fn submit_prompt_tracked(
        &self,
        submission: PromptSubmission,
        origin: PromptOrigin,
    ) -> Result<PromptSubmitOutcome, String> {
        self.submit_prompt_tracked_with_refs_and_carry(
            submission,
            origin,
            Vec::new(),
            true,
            None,
            false,
        )
    }

    /// Submit a prompt carrying over the logical `turn_id` and `resume_attempts` from an
    /// interrupted turn checkpoint so the crash-loop circuit breaker counts accurately.
    pub fn submit_prompt_with_resume_carry(
        &self,
        submission: PromptSubmission,
        origin: PromptOrigin,
        resume_carry: Option<InflightResumeCarry>,
    ) -> Result<PromptSubmitOutcome, String> {
        self.submit_prompt_tracked_with_refs_and_carry(
            submission,
            origin,
            Vec::new(),
            true,
            resume_carry,
            false,
        )
    }

    /// Internal recovery replay: re-deliver an unanswered human prompt to a freshly restarted
    /// Bot worker without appending a duplicate human `UserMessage` bubble into the timeline.
    pub(crate) fn submit_prompt_internal_recovery(
        &self,
        submission: PromptSubmission,
        origin: PromptOrigin,
    ) -> Result<PromptSubmitOutcome, String> {
        self.submit_prompt_tracked_with_refs_and_carry(
            submission,
            origin,
            Vec::new(),
            true,
            None,
            true,
        )
    }

    /// Submit a prompt with optional pre-resolved `<anix-ref>` attachments (e.g. remote Hive
    /// `@bot:<node>/<id>` metadata fetched asynchronously by `anix-web`) and an explicit
    /// Fog-of-War flag controlling whether local `private` bots may be expanded from `@bot:<id>`.
    pub fn submit_prompt_tracked_with_refs(
        &self,
        submission: PromptSubmission,
        origin: PromptOrigin,
        extra_context_refs: Vec<(String, String)>,
        allow_private_bot_refs: bool,
    ) -> Result<PromptSubmitOutcome, String> {
        self.submit_prompt_tracked_with_refs_and_carry(
            submission,
            origin,
            extra_context_refs,
            allow_private_bot_refs,
            None,
            false,
        )
    }

    fn submit_prompt_tracked_with_refs_and_carry(
        &self,
        submission: PromptSubmission,
        origin: PromptOrigin,
        extra_context_refs: Vec<(String, String)>,
        allow_private_bot_refs: bool,
        resume_carry: Option<InflightResumeCarry>,
        suppress_timeline_user_message: bool,
    ) -> Result<PromptSubmitOutcome, String> {
        let PromptSubmission {
            session_id,
            worker_id,
            text,
            media_ids,
            local_media,
            delivery,
            message_id: explicit_message_id,
            visual_ui,
        } = submission;
        let is_human = origin.is_human();
        let raw_submitted_text = text.clone();
        let dedup_client_id = explicit_message_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let canonical_id = self.ensure_session_loaded(&session_id)?;
        let mut to_emit = Vec::new();
        let outcome;
        {
            let mut guard = self.lock_inner();
            if guard.host.session(&canonical_id).is_none() {
                return Err(format!("session `{session_id}` not found"));
            }
            if let Some(ref cid) = dedup_client_id
                && let Some(sess) = guard.host.session_mut(&canonical_id)
                && sess.has_recent_client_message_id(cid)
            {
                let wid = worker_id
                    .clone()
                    .unwrap_or_else(|| sess.focused_worker.clone());
                if is_human {
                    let (prev_preview, rev) = sess.clear_draft_on_submit(&raw_submitted_text);
                    to_emit.push(ServerEvent::DraftUpdated {
                        session_id: canonical_id.clone(),
                        text: String::new(),
                        rev,
                        source_client_id: None,
                    });
                    if prev_preview.is_some() {
                        to_emit.push(ServerEvent::SessionsChanged);
                    }
                }
                drop(guard);
                for ev in to_emit {
                    self.emit(ev);
                }
                return Ok(PromptSubmitOutcome {
                    message_id: cid.clone(),
                    worker_id: wid,
                    queued: false,
                    deduplicated: true,
                });
            }
            if is_human {
                guard.host.focus_session(&canonical_id);
                if let Some(sess) = guard.host.session_mut(&canonical_id) {
                    sess.last_prompt_was_human = true;
                    if sess.meta.read_seq < sess.meta.reply_seq || sess.meta.manually_unread {
                        sess.meta.read_seq = sess.meta.reply_seq;
                        sess.meta.manually_unread = false;
                        sess.persist_meta_if_materialized();
                        to_emit.push(ServerEvent::SessionsChanged);
                    }
                }
            }

            let mut media: Vec<(String, PathBuf)> = Vec::new();
            let mut timeline_media: Vec<TimelineMedia> = Vec::new();
            for mid in &media_ids {
                if let Some(m) = guard.media_store.get(mid) {
                    media.push((m.mime.clone(), m.path.clone()));
                    timeline_media.push(TimelineMedia {
                        id: mid.clone(),
                        url: format!("/api/media/{mid}"),
                        mime: m.mime.clone(),
                        filename: m.filename.clone(),
                    });
                } else if !mid.is_empty()
                    && mid.len() <= 64
                    && mid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
                {
                    for (ext, mime) in [
                        ("png", "image/png"),
                        ("jpg", "image/jpeg"),
                        ("webp", "image/webp"),
                        ("gif", "image/gif"),
                    ] {
                        let candidate = guard.media_dir.join(format!("{mid}.{ext}"));
                        if candidate.is_file() {
                            media.push((mime.to_owned(), candidate));
                            timeline_media.push(TimelineMedia {
                                id: mid.clone(),
                                url: format!("/api/media/{mid}"),
                                mime: mime.to_owned(),
                                filename: format!("{mid}.{ext}"),
                            });
                            break;
                        }
                    }
                }
            }
            for (mime, path) in local_media {
                if path.is_file() {
                    media.push((mime, path));
                }
            }

            let display = if text.trim().is_empty() && !media.is_empty() {
                format!("[{} image(s)]", media.len())
            } else {
                text.clone()
            };
            let mut payload_text = if text.trim().is_empty() && !media.is_empty() {
                "Please inspect the attached image(s).".to_owned()
            } else {
                text
            };

            // Expand custom slash commands (`commands/*.md`) and skills (`skills/*/SKILL.md`)
            // strictly for direct human prompts (never for agent/subagent messages).
            let mut custom_notice: Option<String> = None;
            if is_human {
                let trimmed_in = payload_text.trim();
                if trimmed_in.starts_with('/') {
                    let (cmd_tok, rest_args) = match trimmed_in.find(char::is_whitespace) {
                        Some(idx) => (&trimmed_in[..idx], trimmed_in[idx..].trim()),
                        None => (trimmed_in, ""),
                    };
                    let entries = guard.host.store.discover_custom_slash_entries();
                    if let Some(entry) = entries
                        .into_iter()
                        .find(|e| e.slash_name.eq_ignore_ascii_case(cmd_tok))
                    {
                        match entry.kind {
                            CustomSlashKind::Command(path) => {
                                if let Ok(raw) = std::fs::read_to_string(&path) {
                                    let body = strip_frontmatter(&raw).trim();
                                    payload_text = if body.contains("$ARGUMENTS") {
                                        body.replace("$ARGUMENTS", rest_args)
                                    } else if !rest_args.is_empty() {
                                        format!("{body}\n\n{rest_args}")
                                    } else {
                                        body.to_owned()
                                    };
                                    custom_notice = Some(format!(
                                        "running custom command {} ({})",
                                        entry.slash_name, entry.source_tag
                                    ));
                                }
                            }
                            CustomSlashKind::Skill(skill_md) => {
                                payload_text = if rest_args.is_empty() {
                                    format!(
                                        "Read and follow the skill instructions at `{}`.",
                                        skill_md.display()
                                    )
                                } else {
                                    format!(
                                        "Read and follow the skill instructions at `{}` for this task:\n\n{rest_args}",
                                        skill_md.display()
                                    )
                                };
                                custom_notice = Some(format!(
                                    "invoking skill {} ({})",
                                    entry.slash_name,
                                    skill_md.display()
                                ));
                            }
                        }
                    }
                }
            }

            let wid = worker_id.unwrap_or_else(|| {
                if is_human {
                    guard
                        .host
                        .session(&canonical_id)
                        .map(|s| s.focused_worker.clone())
                        .unwrap_or_else(|| "main".into())
                } else {
                    "main".into()
                }
            });

            let was_persisted = guard
                .host
                .session(&canonical_id)
                .is_some_and(|s| s.persisted);
            let mut title_updated = false;
            if is_human {
                let sess = guard.host.session_mut(&canonical_id).unwrap();
                if sess.meta.title == "New session" {
                    sess.meta.title = truncate_line(&display, 48);
                    sess.meta.updated_at = now_rfc3339();
                    sess.persist_meta_if_materialized();
                    title_updated = true;
                } else if let Some(ref prof) = sess.meta.acp_profile
                    && sess.meta.title == format!("[acp:{prof}] New session")
                {
                    sess.meta.title = format!("[acp:{prof}] {}", truncate_line(&display, 42));
                    sess.meta.updated_at = now_rfc3339();
                    sess.persist_meta_if_materialized();
                    title_updated = true;
                }
            }

            if let PromptOrigin::Workflow {
                ref run_id,
                ref step,
            } = origin
                && let Some(sess) = guard.host.session_mut(&canonical_id)
            {
                let mut meta_changed = false;
                if sess.meta.workflow_run_id.is_none() && !run_id.trim().is_empty() {
                    sess.meta.workflow_run_id = Some(run_id.trim().to_owned());
                    meta_changed = true;
                }
                if !step.trim().is_empty()
                    && sess.meta.workflow_step_key.as_deref() != Some(step.trim())
                {
                    sess.meta.workflow_step_key = Some(step.trim().to_owned());
                    meta_changed = true;
                }
                if meta_changed {
                    sess.persist_meta_if_materialized();
                    title_updated = true;
                }
            }

            if wid == "main" {
                ensure_main_worker_ready_locked(&mut guard, &canonical_id)
                    .map_err(|e| e.to_string())?;
            }

            let plugins_dir = self.plugins_dir.clone();
            let store_dir = self.peer_store_dir.clone();
            let mentions = extract_at_mentions(&payload_text);
            let custom_entries_for_mentions = if mentions.is_empty() {
                Vec::new()
            } else {
                guard.host.store.discover_custom_slash_entries()
            };

            let sess = guard.host.session_mut(&canonical_id).unwrap();
            let mut meta_ctx_dirty = false;
            let mut ctx_blocks: Vec<String> = Vec::new();
            let should_discover_plugins =
                !mentions.is_empty() || (wid == "main" && !sess.meta.is_automated_subsession());
            let discovered_plugins = if should_discover_plugins {
                discover_plugins(&plugins_dir)
            } else {
                Vec::new()
            };

            if is_human
                && wid == "main"
                && !sess.meta.is_automated_subsession()
                && sess.meta.workflow_run_id.is_none()
            {
                // 1. Live UI (`core:visual-ui`, on_toggle).
                let (wrapped, next_ver) = wrap_visual_ui_prompt(
                    &payload_text,
                    visual_ui,
                    sess.meta.visual_ui_spec_version,
                );
                payload_text = wrapped;
                if next_ver != sess.meta.visual_ui_spec_version {
                    sess.meta.visual_ui_spec_version = next_ver;
                    if next_ver > 0 {
                        sess.meta
                            .injected_contexts
                            .insert("core:visual-ui".to_owned(), next_ver.to_string());
                    } else {
                        sess.meta.injected_contexts.remove("core:visual-ui");
                    }
                    meta_ctx_dirty = true;
                }

                // 2. ACP platform orientation (`core:anix-platform`, on_acp_start).
                if sess.meta.acp_profile.is_some()
                    && let Some(block) = apply_incremental_context(
                        &mut sess.meta.injected_contexts,
                        ANIX_PLATFORM_CTX_ID,
                        ANIX_PLATFORM_CTX_VERSION,
                        ANIX_PLATFORM_CTX_PROMPT,
                    )
                {
                    ctx_blocks.push(block);
                    meta_ctx_dirty = true;
                }
            }

            // 2b. Always-On Bot 3-tier KV-Cache-friendly context injection:
            //   Tier 1: `core:bot-runtime` (version-gated, 0 tokens until Anix runtime version bumps)
            //   Tier 2: `bot:<id>:identity` (hash-gated on name/description/instructions/memory_path)
            //   Tier 3: `bot:<id>:state` (hash-gated on dynamic Goals + MEMORY.md + rollover recap)
            if wid == "main"
                && let Some(bot_id) = sess
                    .meta
                    .source
                    .as_deref()
                    .and_then(|s| s.strip_prefix("bot:"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                if sess.meta.acp_profile.is_some()
                    && let Some(block) = apply_incremental_context(
                        &mut sess.meta.injected_contexts,
                        ANIX_PLATFORM_CTX_ID,
                        ANIX_PLATFORM_CTX_VERSION,
                        ANIX_PLATFORM_CTX_PROMPT,
                    )
                {
                    ctx_blocks.push(block);
                    meta_ctx_dirty = true;
                }
                let runtime_prompt = build_bot_runtime_contract_prompt();
                if let Some(block) = apply_incremental_context(
                    &mut sess.meta.injected_contexts,
                    ANIX_BOT_RUNTIME_CTX_ID,
                    ANIX_BOT_RUNTIME_CTX_VERSION,
                    &runtime_prompt,
                ) {
                    ctx_blocks.push(block);
                    meta_ctx_dirty = true;
                }
                let bot_store = BotStore::open_default();
                if let Ok(bot_spec) = bot_store.load(bot_id) {
                    let mem_md = bot_store.read_memory(&bot_spec.id);
                    let mem_path = bot_store.memory_path(&bot_spec.id);
                    let open_goals = bot_store.list_goals(&bot_spec.id, true);
                    let rollover_recap = if bot_spec.previous_session_ids.is_empty() {
                        Vec::new()
                    } else {
                        bot_store.recent_rollover_recap(&bot_spec.id, 6)
                    };

                    let identity_ctx = build_bot_identity_context(&bot_spec, &mem_path);
                    let identity_hash = context_content_hash(&identity_ctx);
                    let identity_key = format!("bot:{}:identity", bot_spec.id);
                    if let Some(block) = apply_incremental_context(
                        &mut sess.meta.injected_contexts,
                        &identity_key,
                        &identity_hash,
                        &identity_ctx,
                    ) {
                        ctx_blocks.push(block);
                        meta_ctx_dirty = true;
                    }

                    let state_ctx =
                        build_bot_state_context(&open_goals, &rollover_recap, &mem_md);
                    if !state_ctx.trim().is_empty() {
                        let state_hash = context_content_hash(&state_ctx);
                        let state_key = format!("bot:{}:state", bot_spec.id);
                        if let Some(block) = apply_incremental_context(
                            &mut sess.meta.injected_contexts,
                            &state_key,
                            &state_hash,
                            &state_ctx,
                        ) {
                            ctx_blocks.push(block);
                            meta_ctx_dirty = true;
                        }
                    }
                }
            }

            // 2c. Passive plugin discovery (`core:anix-plugins`, once per root session, versioned
            //     by catalog hash) + opt-in `manifest.auto_context` bounded SKILL.md injection.
            if wid == "main" && !sess.meta.is_automated_subsession() {
                if let Some(catalog) = build_plugins_catalog_context(&discovered_plugins) {
                    let hash = context_content_hash(&catalog);
                    if let Some(block) = apply_incremental_context(
                        &mut sess.meta.injected_contexts,
                        ANIX_PLUGINS_CTX_ID,
                        &hash,
                        &catalog,
                    ) {
                        ctx_blocks.push(block);
                        meta_ctx_dirty = true;
                    }
                }
                let (auto_blocks, auto_dirty) = resolve_auto_context_plugin_blocks(
                    &discovered_plugins,
                    &mut sess.meta.injected_contexts,
                );
                ctx_blocks.extend(auto_blocks);
                meta_ctx_dirty |= auto_dirty;
            }

            // 3. On-demand incremental `@mention` injection for POSIX Plugins, Skills & Always-On Bots
            //    (0 token cost when unused; works identically for humans and delegated subagents).
            if !mentions.is_empty() || !extra_context_refs.is_empty() {
                let (mention_blocks, changed) = resolve_mention_context_blocks(
                    &mentions,
                    &discovered_plugins,
                    &store_dir,
                    &custom_entries_for_mentions,
                    &extra_context_refs,
                    allow_private_bot_refs,
                    &mut sess.meta.injected_contexts,
                );
                ctx_blocks.extend(mention_blocks);
                meta_ctx_dirty |= changed;
            }

            if meta_ctx_dirty {
                sess.persist_meta_if_materialized();
            }
            let framed_payload = format_model_prompt(&origin, &payload_text);
            let framed_with_ctx = if ctx_blocks.is_empty() {
                framed_payload
            } else {
                prepend_context_blocks(&ctx_blocks, &framed_payload)
            };
            let payload = if let Some(notice) = sess.pending_rewind_notice.take() {
                format!("{notice}\n\n{framed_with_ctx}")
            } else {
                framed_with_ctx
            };
            let maildir_from = origin.to_maildir_from();

            let effective_delivery = if sess.capabilities.supports_native_steer {
                delivery
            } else {
                PromptDelivery::Queue
            };
            let acp_profile = sess.meta.acp_profile.clone();
            let target_acp_mode = sess.meta.acp_mode.clone();
            let Some(st) = sess.workers.get_mut(&wid) else {
                return Err(format!("worker `{wid}` is not running"));
            };
            let pending_pool_switch = wid == "main"
                && st.handle.alive
                && workbench_proto::acp_mode_requires_pool_switch(
                    acp_profile.as_deref(),
                    st.handle.spec.acp_mode.as_deref(),
                    target_acp_mode.as_deref(),
                );
            if pending_pool_switch {
                // Hold queued prompts in memory instead of writing to `<inbox>/new/` while the
                // outgoing ACP pool (e.g. `agy-yolo` Turbo) finishes its active turn, so queued
                // work can never be picked up or steered into the outgoing pool.
                let (msg_id, raw_envelope) =
                    workbench_core::worker::WorkerHandle::format_prompt_maildir_with_id(
                        &payload,
                        &maildir_from,
                        None,
                        &media,
                        PromptDelivery::Queue,
                        explicit_message_id.as_deref(),
                    );
                if st.busy_since.is_none() {
                    st.busy_since = Some(Instant::now());
                }
                st.held_maildir_envelopes
                    .push((Some(msg_id.clone()), raw_envelope));
                st.queued_prompts
                    .push(workbench_core::workbench::QueuedPrompt {
                        id: msg_id.clone(),
                        origin,
                        preview: truncate_line(&display, 80),
                        display,
                        media: timeline_media,
                        custom_notice,
                    });
                outcome = PromptSubmitOutcome {
                    message_id: msg_id,
                    worker_id: wid.clone(),
                    queued: true,
                    deduplicated: false,
                };
            } else {
                let defer_into_queue =
                    st.active_cycle_running || st.awaiting_user_cycle || st.compacting;
                let immediate_steer =
                    defer_into_queue && effective_delivery == PromptDelivery::Steer;
                st.awaiting_user_cycle = true;
                if st.busy_since.is_none() {
                    st.busy_since = Some(Instant::now());
                }
                let msg_id = st
                    .handle
                    .send_prompt_with_delivery_media_and_id(
                        &payload,
                        &maildir_from,
                        &media,
                        effective_delivery,
                        explicit_message_id.as_deref(),
                    )
                    .map_err(|e| e.to_string())?;
                let origin_source = inflight_source_label(&origin);
                let origin_bot_id = inflight_bot_id(&origin, sess.meta.workflow_run_id.as_deref());
                let inflight_display = display.clone();
                if defer_into_queue && !immediate_steer {
                    st.queued_prompts
                        .push(workbench_core::workbench::QueuedPrompt {
                            id: msg_id.clone(),
                            origin,
                            preview: truncate_line(&display, 80),
                            display,
                            media: timeline_media,
                            custom_notice,
                        });
                } else {
                    if immediate_steer {
                        st.in_flight_steers.push(msg_id.clone());
                    }
                    let mut send_patches = sess.timeline.finalize_streams(&wid);
                    if let Some(notice) = custom_notice {
                        send_patches.push(sess.timeline.push_notice(
                            NoticeSeverity::Info,
                            Some(&wid),
                            notice,
                        ));
                    }
                    if !suppress_timeline_user_message {
                        send_patches.push(sess.timeline.push_user_message_with_origin(
                            &wid,
                            display,
                            Some(origin),
                            immediate_steer,
                            timeline_media,
                        ));
                    }
                    if !send_patches.is_empty() {
                        to_emit.push(ServerEvent::TimelinePatches {
                            session_id: canonical_id.clone(),
                            patches: send_patches,
                        });
                    }
                }
                // Atomically checkpoint the active turn on disk whenever a turn starts (or when
                // no checkpoint exists yet), preserving carried-over `turn_id` / `resume_attempts`.
                if sess.persisted && (!defer_into_queue || sess.active_inflight.is_none()) {
                    let rec = InflightTurnRecord::start(
                        msg_id.clone(),
                        canonical_id.clone(),
                        origin_bot_id,
                        wid.clone(),
                        &inflight_display,
                        origin_source,
                        workbench_proto::now_unix_secs(),
                        resume_carry,
                    );
                    let _ = save_inflight_turn(&sess.session_dir, &rec);
                    sess.active_inflight = Some(rec);
                }
                outcome = PromptSubmitOutcome {
                    message_id: msg_id,
                    worker_id: wid.clone(),
                    queued: defer_into_queue && !immediate_steer,
                    deduplicated: false,
                };
            }
            if let Some(ref cid) = dedup_client_id {
                sess.record_client_message_id(cid);
            }
            let mut draft_preview_cleared = false;
            if is_human && !suppress_timeline_user_message {
                let (prev_preview, rev) = sess.clear_draft_on_submit(&raw_submitted_text);
                draft_preview_cleared = prev_preview.is_some();
                to_emit.insert(
                    0,
                    ServerEvent::DraftUpdated {
                        session_id: canonical_id.clone(),
                        text: String::new(),
                        rev,
                        source_client_id: None,
                    },
                );
            }
            to_emit.push(ServerEvent::WorkersUpdated {
                session_id: canonical_id.clone(),
                focused_worker: sess.focused_worker.clone(),
                policy: sess.approvals.policy,
                capabilities: sess.capabilities.clone(),
                acp_replay_pending: sess.acp_replay_pending,
                workers: sess.workers_snapshot(Instant::now()),
            });
            if title_updated || !was_persisted || draft_preview_cleared {
                to_emit.push(ServerEvent::SessionsChanged);
            }
        }
        for ev in to_emit {
            self.emit(ev);
        }
        Ok(outcome)
    }
}

const MAX_INJECTED_CTX_BYTES: usize = 24 * 1024;
const MAX_AUTO_CONTEXT_BYTES: usize = 4 * 1024;
const MAX_TOTAL_AUTO_CONTEXT_BYTES: usize = 12 * 1024;
const MAX_REF_JSON_BYTES: usize = 8 * 1024;

fn inflight_source_label(origin: &PromptOrigin) -> String {
    match origin {
        PromptOrigin::Human => "human".to_owned(),
        PromptOrigin::Agent { .. } => "agent".to_owned(),
        PromptOrigin::Subagent { .. } => "subagent".to_owned(),
        PromptOrigin::Workflow { run_id, .. } => {
            if run_id.starts_with("bot:") {
                run_id.clone()
            } else {
                format!("workflow:{run_id}")
            }
        }
    }
}

fn inflight_bot_id(origin: &PromptOrigin, meta_wf_run_id: Option<&str>) -> Option<String> {
    if let PromptOrigin::Workflow { run_id, .. } = origin
        && let Some(id) = run_id.strip_prefix("bot:")
        && !id.trim().is_empty()
    {
        return Some(id.trim().to_owned());
    }
    meta_wf_run_id
        .and_then(|r| r.strip_prefix("bot:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn read_bounded_context_file_with_limit(path: &Path, max_bytes: usize) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = strip_frontmatter(&raw).trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_owned());
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!(
        "{}\n\n[truncated; full document at `{}`]",
        &trimmed[..end],
        path.display()
    ))
}

fn read_bounded_context_file(path: &Path) -> Option<String> {
    read_bounded_context_file_with_limit(path, MAX_INJECTED_CTX_BYTES)
}

fn resolve_auto_context_plugin_blocks(
    plugins: &[InstalledPlugin],
    injected: &mut BTreeMap<String, String>,
) -> (Vec<String>, bool) {
    let mut blocks = Vec::new();
    let mut dirty = false;
    let mut total_bytes = 0usize;

    for p in plugins {
        if !p.manifest.auto_context {
            continue;
        }
        let Some(rel) = p.manifest.context.as_deref() else {
            continue;
        };
        if total_bytes >= MAX_TOTAL_AUTO_CONTEXT_BYTES {
            break;
        }
        let remaining = (MAX_TOTAL_AUTO_CONTEXT_BYTES - total_bytes).min(MAX_AUTO_CONTEXT_BYTES);
        let Some(body) = resolve_contained_plugin_path(&p.dir, rel)
            .ok()
            .and_then(|path| read_bounded_context_file_with_limit(&path, remaining))
        else {
            continue;
        };
        let ctx_id = format!("plugin:{}", p.manifest.id);
        let hash = context_content_hash(&body);
        if let Some(block) = apply_incremental_context(injected, &ctx_id, &hash, &body) {
            total_bytes += block.len();
            blocks.push(block);
            dirty = true;
        }
    }

    (blocks, dirty)
}

fn resolve_mention_context_blocks(
    mentions: &[String],
    plugins: &[InstalledPlugin],
    store_dir: &Path,
    custom_entries: &[CustomSlashEntry],
    extra_context_refs: &[(String, String)],
    allow_private_bot_refs: bool,
    injected: &mut BTreeMap<String, String>,
) -> (Vec<String>, bool) {
    let mut blocks: Vec<String> = Vec::new();
    let mut dirty = false;
    let store = PeerStore::open(store_dir.to_path_buf());
    let mut pre_resolved: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (ref_id, body) in extra_context_refs {
        let key = ref_id.trim();
        if key.is_empty() {
            continue;
        }
        pre_resolved.insert(key.to_ascii_lowercase());
        if !body.trim().is_empty() {
            blocks.push(format_context_ref(key, body));
        }
    }

    for raw_tok in mentions {
        let lower = raw_tok.to_ascii_lowercase();
        if pre_resolved.contains(&lower) {
            continue;
        }

        // A. POSIX plugin mention: `@<prefix>` or `@<prefix>:<subkey>`
        let mut matched_plugin = false;
        for p in plugins {
            let Some(ref m) = p.manifest.mention else {
                continue;
            };
            let prefix = m.prefix.as_str();
            let subkey = if lower == prefix {
                Some("")
            } else if lower.starts_with(&format!("{prefix}:")) {
                Some(&raw_tok[prefix.len() + 1..])
            } else {
                None
            };
            let Some(subkey) = subkey else {
                continue;
            };
            matched_plugin = true;

            // 1. Incrementally inject plugin's SKILL.md / context doc ONCE per session.
            let ctx_body = p
                .manifest
                .context
                .as_deref()
                .and_then(|rel| resolve_contained_plugin_path(&p.dir, rel).ok())
                .and_then(|path| read_bounded_context_file(&path))
                .or_else(|| {
                    if p.manifest.description.trim().is_empty() {
                        None
                    } else {
                        Some(format!(
                            "Plugin `{}` ({}): {}",
                            p.manifest.id, p.manifest.name, p.manifest.description
                        ))
                    }
                });
            if let Some(body) = ctx_body {
                let ctx_id = format!("plugin:{}", p.manifest.id);
                let hash = context_content_hash(&body);
                if let Some(block) = apply_incremental_context(injected, &ctx_id, &hash, &body) {
                    blocks.push(block);
                    dirty = true;
                }
            }

            // 2. If `@<prefix>:<subkey>` referenced a specific PeerStore record, attach it for this turn.
            let clean_sub = subkey.trim();
            if !clean_sub.is_empty()
                && let Some(ref ns) = m.namespace
            {
                let kp = m.key_prefix.as_deref().unwrap_or("");
                let direct_key = format!("{kp}{clean_sub}");
                let found = store
                    .get_record(ns, &direct_key)
                    .ok()
                    .flatten()
                    .or_else(|| store.get_record(ns, clean_sub).ok().flatten())
                    .or_else(|| {
                        // Convenient short-ID fallback: `@tree:live-ui` resolves `node/anix/live-ui`
                        let suffix = format!("/{clean_sub}");
                        store
                            .list_records(ns, false, m.key_prefix.as_deref())
                            .ok()?
                            .into_iter()
                            .find(|r| r.key.ends_with(&suffix))
                    });
                if let Some(rec) = found {
                    let payload = serde_json::json!({
                        "namespace": rec.ns,
                        "key": rec.key,
                        "origin_node": rec.origin_node,
                        "ts_ms": rec.ts_ms,
                        "value": rec.value,
                    });
                    if let Ok(mut json_str) = serde_json::to_string_pretty(&payload) {
                        if json_str.len() > MAX_REF_JSON_BYTES {
                            let mut end = MAX_REF_JSON_BYTES;
                            while end > 0 && !json_str.is_char_boundary(end) {
                                end -= 1;
                            }
                            json_str.truncate(end);
                            json_str.push_str("\n... [truncated]");
                        }
                        blocks.push(format_context_ref(raw_tok, &json_str));
                    }
                }
            }
            break;
        }
        if matched_plugin {
            continue;
        }

        // B. Always-On Bot mention: bare `@<id>`, explicit `@bot:<id>`, or `@bot:<node_id>/<id>`
        let explicit_bot = lower.starts_with("bot:");
        let bot_spec_opt = if explicit_bot {
            raw_tok
                .get(4..)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        } else if !raw_tok.contains(':')
            && !raw_tok.contains('/')
            && workbench_core::bots::validate_bot_id(raw_tok).is_ok()
        {
            Some(raw_tok.as_str())
        } else {
            None
        };
        if let Some(spec_raw) = bot_spec_opt {
            let (remote_node, bot_id) = match spec_raw.split_once('/') {
                Some((node, bid))
                    if !node.trim().is_empty()
                        && !bid.trim().is_empty()
                        && !node.trim().eq_ignore_ascii_case("local") =>
                {
                    (Some(node.trim()), bid.trim())
                }
                Some((_, bid)) => (None, bid.trim()),
                None => (None, spec_raw),
            };
            if let Some(node_id) = remote_node {
                let mcp_send_id = workbench_proto::format_bot_send_id(Some(node_id), bot_id);
                let payload = serde_json::json!({
                    "kind": "bot",
                    "bot_id": bot_id,
                    "host_node": node_id,
                    "reachable": false,
                    "how_to_contact": {
                        "mcp_send_id": mcp_send_id,
                        "cli": format!("anix-agent bot send --node {node_id} {bot_id} \"<message>\""),
                        "note": "Remote bot metadata was not fetched live; call `anix` MCP `send(id=mcp_send_id, message=\"...\", intent=\"request\", wait_s=0)` or run `cli`.",
                    },
                });
                if let Ok(json_str) = serde_json::to_string_pretty(&payload) {
                    blocks.push(format_context_ref(raw_tok, &json_str));
                }
                continue;
            }
            let bot_store = BotStore::open_default();
            if let Ok(bot) = bot_store.load(bot_id) {
                if allow_private_bot_refs || bot.export != BotExportScope::Private {
                    let open_goals: Vec<serde_json::Value> = bot_store
                        .list_goals(&bot.id, true)
                        .into_iter()
                        .take(8)
                        .map(|g| {
                            serde_json::json!({
                                "id": g.id,
                                "title": g.title,
                                "status": g.status.as_str(),
                            })
                        })
                        .collect();
                    let mcp_send_id = workbench_proto::format_bot_send_id(None, &bot.id);
                    let payload = serde_json::json!({
                        "kind": "bot",
                        "bot_id": bot.id,
                        "name": bot.name,
                        "description": bot.description,
                        "host_node": "local",
                        "enabled": bot.enabled,
                        "acp_profile": bot.binding.acp_profile,
                        "open_goals": open_goals,
                        "how_to_contact": {
                            "mcp_send_id": mcp_send_id,
                            "cli": format!("anix-agent bot send {} \"<message>\"", bot.id),
                            "note": "Call `anix` MCP `send(id=mcp_send_id, message=\"...\", intent=\"request\", wait_s=0)` (or `intent=\"notice\"` for one-way handoff), or run `cli`. Cold wake and session roll-over are handled automatically.",
                        },
                    });
                    if let Ok(json_str) = serde_json::to_string_pretty(&payload) {
                        blocks.push(format_context_ref(raw_tok, &json_str));
                    }
                }
                continue;
            }
            if explicit_bot {
                continue;
            }
            // Bare token didn't match a local bot; fall through to Skill lookup below.
        }

        // C. Installed Skill mention: `@skill:<name>` or exact `@<skill-name>`
        let skill_needle = lower.strip_prefix("skill:").unwrap_or(lower.as_str());
        if skill_needle.is_empty() || skill_needle.contains('/') {
            continue;
        }
        if let Some(entry) = custom_entries.iter().find(|e| {
            matches!(e.kind, CustomSlashKind::Skill(_))
                && e.slash_name
                    .trim_start_matches('/')
                    .eq_ignore_ascii_case(skill_needle)
        }) && let CustomSlashKind::Skill(ref skill_md) = entry.kind
            && let Some(body) = read_bounded_context_file(skill_md)
        {
            let canon_name = entry
                .slash_name
                .trim_start_matches('/')
                .to_ascii_lowercase();
            let ctx_id = format!("skill:{canon_name}");
            let hash = context_content_hash(&body);
            let full_body = format!(
                "Skill `{canon_name}` (source: `{}`):\n\n{body}",
                skill_md.display()
            );
            if let Some(block) = apply_incremental_context(injected, &ctx_id, &hash, &full_body) {
                blocks.push(block);
                dirty = true;
            }
        }
    }

    (blocks, dirty)
}
