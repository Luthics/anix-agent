//! Authoritative prompt submission with daemon-stamped [`PromptOrigin`] semantics.

use std::path::PathBuf;
use std::time::Instant;

use workbench_core::session::{CustomSlashKind, now_rfc3339};
use workbench_core::workbench::NoticeSeverity;
use workbench_proto::{
    PromptDelivery, PromptOrigin, ServerEvent, TimelineMedia, format_model_prompt,
    strip_frontmatter, wrap_visual_ui_prompt,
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
        let canonical_id = self.ensure_session_loaded(&session_id)?;
        let mut to_emit = Vec::new();
        {
            let mut guard = self.lock_inner();
            if guard.host.session(&canonical_id).is_none() {
                return Err(format!("session `{session_id}` not found"));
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

            let sess = guard.host.session_mut(&canonical_id).unwrap();
            if is_human
                && wid == "main"
                && !sess.meta.is_automated_subsession()
                && sess.meta.workflow_run_id.is_none()
            {
                let (wrapped, next_ver) =
                    wrap_visual_ui_prompt(&payload_text, visual_ui, sess.meta.visual_ui_spec_version);
                payload_text = wrapped;
                if next_ver != sess.meta.visual_ui_spec_version {
                    sess.meta.visual_ui_spec_version = next_ver;
                    sess.persist_meta_if_materialized();
                }
            }
            let framed_payload = format_model_prompt(&origin, &payload_text);
            let payload = if let Some(notice) = sess.pending_rewind_notice.take() {
                format!("{notice}\n\n{framed_payload}")
            } else {
                framed_payload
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
                        id: msg_id,
                        origin,
                        preview: truncate_line(&display, 80),
                        display,
                        media: timeline_media,
                        custom_notice,
                    });
            } else {
                let defer_into_queue =
                    st.active_cycle_running || st.awaiting_user_cycle || st.compacting;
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
                if defer_into_queue {
                    st.queued_prompts
                        .push(workbench_core::workbench::QueuedPrompt {
                            id: msg_id,
                            origin,
                            preview: truncate_line(&display, 80),
                            display,
                            media: timeline_media,
                            custom_notice,
                        });
                } else {
                    let mut send_patches = sess.timeline.finalize_streams(&wid);
                    if let Some(notice) = custom_notice {
                        send_patches.push(sess.timeline.push_notice(
                            NoticeSeverity::Info,
                            Some(&wid),
                            notice,
                        ));
                    }
                    send_patches.push(sess.timeline.push_user_message_with_origin(
                        &wid,
                        display,
                        Some(origin),
                        false,
                        timeline_media,
                    ));
                    to_emit.push(ServerEvent::TimelinePatches {
                        session_id: canonical_id.clone(),
                        patches: send_patches,
                    });
                }
            }
            let mut draft_cleared = false;
            if is_human && let Some((_, _, rev)) = sess.set_draft_text("") {
                draft_cleared = true;
                to_emit.insert(
                    0,
                    ServerEvent::DraftUpdated {
                        session_id: canonical_id.clone(),
                        text: String::new(),
                        rev,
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
            if title_updated || !was_persisted || draft_cleared {
                to_emit.push(ServerEvent::SessionsChanged);
            }
        }
        for ev in to_emit {
            self.emit(ev);
        }
        Ok(())
    }
}
