use std::process::Command;

use super::*;

#[test]
fn cold_subagent_filter_protects_active_items_and_collect_git_diff_handles_binary_untracked() {
    let base_item = |updated_at: &str| SessionListItem {
        id: "s-child".into(),
        title: "Subagent".into(),
        cwd: "/Users/me/.local/share/anix/worktrees/sub-abcd1234".into(),
        is_current_project: false,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: updated_at.into(),
        model: None,
        provider: None,
        acp_profile: Some("codex".into()),
        acp_session_id: None,
        import_source: None,
        parent_session_id: Some("s-root".into()),
        parent_node: None,
        delegated_by: Some("codex".into()),
        workspace_mode: Some("worktree".into()),
        policy: Some(ApprovalPolicy::Plan),
        acp_mode: None,
        worktree_branch: None,
        worktree_repo_root: None,
        workflow_run_id: None,
        workflow_step_key: None,
        source: None,
        muted_in_sidebar: false,
        turn_count: 1,
        is_open: false,
        is_busy: false,
        has_unread: false,
        has_pending_approval: false,
        has_pending_elicitation: false,
        last_preview: None,
        draft_preview: None,
        active_activity: None,
    };
    let cutoff = workbench_proto::parse_rfc3339_unix("2026-06-01T00:00:00Z").unwrap() as u64;
    // Old idle subagent -> cold.
    assert!(is_cold_subagent_item(
        &base_item("2026-05-01T00:00:00Z"),
        cutoff
    ));
    // Recent idle subagent -> hot.
    assert!(!is_cold_subagent_item(
        &base_item("2026-06-02T00:00:00Z"),
        cutoff
    ));
    // Any active/unread/open/pending flag protects even old subagents from cold hiding.
    for mutate in [
        |it: &mut SessionListItem| it.is_open = true,
        |it: &mut SessionListItem| it.is_busy = true,
        |it: &mut SessionListItem| it.has_unread = true,
        |it: &mut SessionListItem| it.has_pending_approval = true,
        |it: &mut SessionListItem| it.has_pending_elicitation = true,
    ] {
        let mut it = base_item("2026-01-01T00:00:00Z");
        mutate(&mut it);
        assert!(!is_cold_subagent_item(&it, cutoff));
    }

    // Root non-subagent chat is never classified as cold subagent.
    let mut root = base_item("2026-01-01T00:00:00Z");
    root.parent_session_id = None;
    root.delegated_by = None;
    root.cwd = "/Users/me/proj".into();
    assert!(!is_cold_subagent_item(&root, cutoff));

    // Fuzzy file scoring ranks exact filename match > subsequence > non-match.
    assert!(
        fuzzy_file_score("src/main.rs", "main.rs").unwrap()
            > fuzzy_file_score("src/domain_runner.rs", "main.rs").unwrap()
    );
    assert!(fuzzy_file_score("src/lib.rs", "zzz").is_none());

    // `collect_git_diff` on a real offline temp git repo with modified, untracked text & binary.
    let dir = std::env::temp_dir().join(format!("ax-eng-diff-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    git(&["init", "--quiet"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("tracked.rs"), "fn a() {}\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init", "--quiet"]);

    std::fs::write(dir.join("tracked.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    std::fs::write(dir.join("new.txt"), "line1\nline2\n").unwrap();
    std::fs::write(dir.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();

    let diff = collect_git_diff(&dir);
    assert!(diff.is_git_repo);
    assert!(diff.branch.is_some());
    let tracked = diff.files.iter().find(|f| f.path == "tracked.rs").unwrap();
    assert_eq!(tracked.additions, 1);
    let untracked = diff.files.iter().find(|f| f.path == "new.txt").unwrap();
    assert_eq!(untracked.status, "??");
    assert_eq!(untracked.additions, 2);
    let bin = diff.files.iter().find(|f| f.path == "bin.dat").unwrap();
    assert!(bin.diff.contains("Binary file"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persisted_hydration_preserves_auto_policy_and_cold_acp_prefs() {
    let dir = std::env::temp_dir().join(format!("ax-hydrate-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let meta = SessionMeta {
        id: "s-auto-agy".into(),
        title: "Persisted Auto AGY".into(),
        cwd: dir.clone(),
        created_at: "2026-12-16T00:00:00Z".into(),
        updated_at: "2026-12-16T01:00:00Z".into(),
        agent_path: dir.join("default.agent"),
        model: Some("gemini-4-neon".into()),
        provider: Some("acp:agy".into()),
        reasoning_effort: Some("high".into()),
        acp_profile: Some("agy".into()),
        acp_session_id: Some("ext-123".into()),
        acp_mode: Some("auto".into()),
        import_source: None,
        external_session_id: None,
        last_context_tokens: Some(42_000),
        last_context_max_tokens: Some(1_048_576),
        last_supports_compact: None,
        reply_seq: 1,
        completion_seq: 1,
        read_seq: 1,
        manually_unread: false,
        last_preview: None,
        parent_session_id: None,
        parent_node: None,
        parent_bot_id: None,
        goal_id: None,
        delegated_by: None,
        workspace_mode: Some("direct".into()),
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
        active_wal: dir.join("main.wal.jsonl"),
        active_leaf: None,
        approval_policy: ApprovalPolicy::Auto,
    };
    save_session_meta(&dir, &meta).unwrap();

    // Even when global default_mode is Ask (passed as policy_override=None), hydration must keep Auto,
    // preserve ACP draft model/provider/max_tokens, and seed cold capabilities mode/effort.
    let sess = hydration::hydrate_persisted_session_runtime(
        dir.clone(),
        meta,
        None,
        HashSet::new(),
        &dir,
        Some(("native-model".into(), "openai".into(), 256_000)),
    );
    assert_eq!(sess.approvals.policy, ApprovalPolicy::Auto);
    assert_eq!(sess.meta.approval_policy, ApprovalPolicy::Auto);
    assert_eq!(sess.draft_model, "gemini-4-neon");
    assert_eq!(sess.draft_provider, "acp:agy");
    assert_eq!(sess.draft_max_tokens, 1_048_576);
    assert_eq!(
        sess.capabilities
            .mode
            .as_ref()
            .and_then(|m| m.current.as_deref()),
        Some("auto")
    );
    assert_eq!(
        sess.capabilities
            .effort
            .as_ref()
            .and_then(|e| e.current.as_deref()),
        Some("high")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_human_prompt_and_status_probe_preserve_focus_unread_title_and_maildir_origin() {
    let tmp = std::env::temp_dir().join(format!("ax-orig-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();

    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.join("fake-anix");
        // Sleep briefly without draining inbox so we can inspect the delivered Maildir envelope on disk.
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = tmp.join("fake-anix.cmd");
        // Exit cleanly without draining inbox so we can inspect the delivered Maildir envelope on disk.
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("start engine");

    let human_sid = engine.active_session_id();
    let bg = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            background: true,
            ..Default::default()
        })
        .expect("create bg session");
    let bg_sid = bg.session_id.clone();
    assert_eq!(engine.active_session_id(), human_sid);

    // Mark background session as having an unread reply (`reply_seq=2, read_seq=1`).
    {
        let mut guard = engine.lock_inner();
        let sess = guard.host.session_mut(&bg_sid).unwrap();
        sess.meta.reply_seq = 2;
        sess.meta.read_seq = 1;
    }

    // 1. `session_delegation_status` must NOT steal host focus.
    let status = engine
        .session_delegation_status(&bg_sid)
        .expect("delegation status");
    assert_eq!(engine.active_session_id(), human_sid);
    assert_eq!(status["id"], bg_sid);
    assert_eq!(status["reply_seq"], 2);

    // 2. Agent prompt to background session must NOT steal focus, advance `read_seq`, or rename
    //    `"New session"`, while framing the Maildir payload and preserving clean display text.
    let agent_origin = workbench_proto::PromptOrigin::Agent {
        node_id: Some("peer-node".into()),
        session_id: Some("s-caller".into()),
        hop: 2,
        intent: None,
        message_id: None,
        in_reply_to: None,
    };
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: bg_sid.clone(),
                worker_id: None,
                text: "/review check this".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: workbench_proto::PromptDelivery::Queue,
                message_id: None,
                visual_ui: None,
            },
            agent_origin.clone(),
        )
        .expect("submit agent prompt");

    assert_eq!(engine.active_session_id(), human_sid);
    let (title, read_seq, inbox_dir, first_msg) = {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&bg_sid).unwrap();
        (
            sess.meta.title.clone(),
            sess.meta.read_seq,
            sess.main_inbox_dir(),
            sess.timeline.items().last().cloned(),
        )
    };
    assert_eq!(title, "New session");
    assert_eq!(read_seq, 1, "agent prompt must not mark session read");
    assert!(matches!(
        first_msg.map(|i| i.kind),
        Some(workbench_proto::TimelineItemKind::UserMessage { text, origin, .. })
            if text == "/review check this" && origin.as_ref() == Some(&agent_origin)
    ));

    // Verify Maildir envelope has daemon-stamped `Anix-From` and framed `[Anix Agent Message]`.
    let new_dir = inbox_dir.join("new");
    let raw_maildir = std::fs::read_dir(&new_dir)
        .unwrap()
        .flatten()
        .find_map(|e| std::fs::read_to_string(e.path()).ok())
        .expect("maildir file written");
    assert!(raw_maildir.contains(&format!("Anix-From: {}", agent_origin.to_maildir_from())));
    assert!(raw_maildir.contains("[Anix Agent Message]"));
    assert!(raw_maildir.contains("/review check this"));

    // 3. Parent-side RemoteChildRef persistence roundtrip.
    engine
        .register_remote_child(&human_sid, "worker-a", "s-remote-1", 0, true)
        .expect("register remote child");
    let active = engine.list_active_remote_children(false);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].0, human_sid);
    assert_eq!(active[0].1.node_id, "worker-a");
    assert_eq!(active[0].1.session_id, "s-remote-1");

    engine.advance_remote_child_progress(
        &human_sid,
        "worker-a",
        "s-remote-1",
        Some(3),
        Some(None),
        Some(false),
    );
    assert!(engine.list_active_remote_children(false).is_empty());

    engine.reactivate_remote_child("worker-a", "s-remote-1");
    let reactivated = engine.list_active_remote_children(false);
    assert_eq!(reactivated.len(), 1);
    assert_eq!(reactivated[0].1.last_completion_seq, 3);

    engine.unregister_remote_child("worker-a", "s-remote-1");
    assert!(engine.list_active_remote_children(false).is_empty());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn acp_mode_switch_confirms_before_widening_and_holds_queue_across_pool_switch() {
    use workbench_core::workbench::QueuedPrompt;
    use workbench_proto::{
        AcpRunStartMeta, BackendCapabilities, ClientCommand, ModeControlSpec, ModeOptionInfo,
        PromptDelivery, PromptOrigin,
    };

    let tmp = std::env::temp_dir().join(format!("ax-acp-mode-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();

    #[cfg(unix)]
    let fake_bin = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.join("fake-acp");
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_bin = {
        let p = tmp.join("fake-acp.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_bin.clone()),
        acp_bin: Some(fake_bin),
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Plan),
    })
    .expect("start engine");

    let sid = engine.active_session_id();
    let inbox_dir = {
        let mut guard = engine.lock_inner();
        {
            let sess = guard.host.session_mut(&sid).unwrap();
            sess.meta.acp_profile = Some("agy".into());
            sess.meta.acp_mode = Some("plan".into());
            sess.meta.approval_policy = ApprovalPolicy::Plan;
            sess.approvals.policy = ApprovalPolicy::Plan;
        }
        ensure_main_worker_ready_locked(&mut guard, &sid).expect("spawn fake acp worker");

        let sess = guard.host.session_mut(&sid).unwrap();
        let mut caps = BackendCapabilities::for_acp("agy", None);
        caps.supports_native_steer = true;
        caps.mode = Some(Box::new(ModeControlSpec {
            config_id: Some("mode".into()),
            current: Some("plan".into()),
            options: vec![
                ModeOptionInfo {
                    id: "plan".into(),
                    label: "Plan".into(),
                    description: None,
                    group: None,
                },
                ModeOptionInfo {
                    id: "review".into(),
                    label: "Review".into(),
                    description: None,
                    group: None,
                },
                ModeOptionInfo {
                    id: "auto".into(),
                    label: "Auto".into(),
                    description: None,
                    group: None,
                },
                workbench_proto::agy_bypass_mode_option(),
            ],
        }));
        sess.capabilities = caps;
        let w = sess.workers.get_mut("main").unwrap();
        w.handle.alive = true;
        w.handle.busy = false;
        w.handle.spec.acp_mode = Some("plan".into());
        w.busy_since = None;
        sess.main_inbox_dir()
    };

    // 1. Astra #14: Widening `Plan -> Auto` on an idle ACP worker sends `set_config`, but must
    //    NOT widen Host `approvals.policy` until ACP confirms via `RunStart`.
    engine
        .execute_command(ClientCommand::SetPolicy {
            session_id: sid.clone(),
            policy: ApprovalPolicy::Auto,
            mode: Some("auto".into()),
        })
        .expect("widening set_policy succeeds");
    {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&sid).unwrap();
        assert_eq!(
            sess.approvals.policy,
            ApprovalPolicy::Plan,
            "widening must wait for ACP RunStart confirmation"
        );
        assert_eq!(sess.meta.approval_policy, ApprovalPolicy::Plan);
    }
    let new_files: Vec<String> = std::fs::read_dir(inbox_dir.join("new"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect();
    assert!(
        new_files
            .iter()
            .any(|raw| raw.contains("Anix-Control: set_config") && raw.contains("\"auto\"")),
        "expected set_config mode=auto in inbox: {new_files:?}"
    );

    // Once ACP confirms `active_mode = auto` in `RunStart`, Host updates policy cleanly.
    {
        let mut guard = engine.lock_inner();
        let sess = guard.host.session_mut(&sid).unwrap();
        let inst_id = sess.workers.get("main").unwrap().handle.instance_id;
        sess.apply_worker_event(
            workbench_core::worker::WorkerMessage {
                instance_id: inst_id,
                event: workbench_core::worker::WorkerEvent::RunStart {
                    worker_id: "main".into(),
                    model: "gemini-4-neon".into(),
                    provider: "acp:agy".into(),
                    shell: "acp".into(),
                    leaf_id: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    acp_meta: Some(Box::new(AcpRunStartMeta {
                        session_id: None,
                        acp_pid: None,
                        available_models: Vec::new(),
                        model_options: Vec::new(),
                        thought_level: None,
                        thought_config_id: None,
                        available_thought_levels: Vec::new(),
                        mode_config_id: Some("mode".into()),
                        active_mode: Some("auto".into()),
                        mode_options: Vec::new(),
                        supports_load_session: true,
                        supports_native_steer: true,
                        supports_fork: true,
                        available_commands: Vec::new(),
                    })),
                },
            },
            std::time::Instant::now(),
        );
        assert_eq!(sess.approvals.policy, ApprovalPolicy::Auto);
        assert_eq!(sess.meta.acp_mode.as_deref(), Some("auto"));
    }

    // 2. Narrowing `Auto -> Plan` takes effect immediately (fail-closed).
    engine
        .execute_command(ClientCommand::SetPolicy {
            session_id: sid.clone(),
            policy: ApprovalPolicy::Plan,
            mode: Some("plan".into()),
        })
        .expect("narrowing set_policy succeeds");
    {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&sid).unwrap();
        assert_eq!(sess.approvals.policy, ApprovalPolicy::Plan);
    }

    // 3. Astra #15: Exiting `agy-yolo` Turbo while busy with a queued prompt must immediately
    //    stash the queued prompt off `<inbox>/new/`, hold newly submitted prompts off disk too,
    //    and reject `SteerQueued` into the outgoing pool.
    {
        let mut guard = engine.lock_inner();
        let sess = guard.host.session_mut(&sid).unwrap();
        sess.meta.acp_mode = Some(workbench_proto::AGY_BYPASS_MODE_ID.into());
        sess.meta.approval_policy = ApprovalPolicy::Auto;
        sess.approvals.policy = ApprovalPolicy::Auto;
        let w = sess.workers.get_mut("main").unwrap();
        w.handle.spec.acp_mode = Some(workbench_proto::AGY_BYPASS_MODE_ID.into());
        w.handle.busy = true;
        w.active_cycle_running = true;
        w.awaiting_user_cycle = true;
        let q1_id = w
            .handle
            .send_prompt_with_delivery_and_media(
                "queued on turbo",
                "human",
                &[],
                PromptDelivery::Queue,
            )
            .expect("enqueue initial prompt");
        w.queued_prompts.push(QueuedPrompt {
            id: q1_id,
            origin: PromptOrigin::Human,
            preview: "queued on turbo".into(),
            display: "queued on turbo".into(),
            media: Vec::new(),
            custom_notice: None,
        });
    }

    engine
        .execute_command(ClientCommand::SetPolicy {
            session_id: sid.clone(),
            policy: ApprovalPolicy::Ask,
            mode: Some("review".into()),
        })
        .expect("exit turbo while busy");

    // Submit a second follow-up while the pool switch is still pending.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "second queued after exit turbo".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Steer,
                message_id: None,
                visual_ui: None,
            },
            PromptOrigin::Human,
        )
        .expect("hold second queued prompt");

    // SteerQueued must be rejected while pool switch is pending.
    let steer_err = engine
        .execute_command(ClientCommand::SteerQueued {
            session_id: sid.clone(),
            worker_id: Some("main".into()),
            message_id: None,
        })
        .expect_err("steer must not run queued prompts on outgoing agy-yolo pool");
    assert!(steer_err.contains("pool switch"));

    {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&sid).unwrap();
        assert_eq!(sess.approvals.policy, ApprovalPolicy::Ask);
        assert_eq!(sess.meta.acp_mode.as_deref(), Some("review"));
        let w = sess.workers.get("main").unwrap();
        assert!(
            !w.awaiting_user_cycle,
            "awaiting_user_cycle must be cleared so Idle triggers pool switch right after active turn"
        );
        assert_eq!(w.queued_prompts.len(), 2);
        assert_eq!(w.held_maildir_envelopes.len(), 2);
        assert!(w.held_maildir_envelopes[0].1.contains("queued on turbo"));
        assert!(
            w.held_maildir_envelopes[1]
                .1
                .contains("second queued after exit turbo")
        );
    }

    // Confirm ZERO prompt envelopes remain on disk in `<inbox>/new/` (only `set_config` controls).
    let remaining_prompts: Vec<String> = std::fs::read_dir(inbox_dir.join("new"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter(|raw| !raw.contains("Anix-Control: set_config"))
        .collect();
    assert!(
        remaining_prompts.is_empty(),
        "outgoing agy-yolo inbox must contain zero prompt files: {remaining_prompts:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn session_composer_draft_syncs_and_only_clears_on_human_send() {
    use workbench_proto::{AgentMessageIntent, ClientCommand, PromptDelivery, PromptOrigin};

    let tmp = std::env::temp_dir().join(format!("ax-draft-test-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();

    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.join("fake-anix");
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = tmp.join("fake-anix.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("start engine");
    let mut rx = engine.subscribe_events();
    let sid = engine.active_session_id();

    // 1. SetDraft stores normalized text, increments rev, exposes sidebar draft_preview, and emits DraftUpdated with source_client_id.
    engine
        .execute_command(ClientCommand::SetDraft {
            session_id: sid.clone(),
            text: "check   the\nfailing test  ".into(),
            client_id: Some("tab_sender_1".into()),
        })
        .expect("set draft");
    let snap = engine.open_or_get_session(&sid).expect("snapshot");
    assert_eq!(snap.draft_text, "check   the\nfailing test  ");
    assert_eq!(snap.draft_rev, 1);
    let list_item = engine
        .list_sessions()
        .into_iter()
        .find(|s| s.id == sid)
        .expect("session in list");
    assert_eq!(
        list_item.draft_preview.as_deref(),
        Some("check the failing test")
    );

    // 2. Redundant identical SetDraft is a no-op (does not bump rev).
    engine
        .execute_command(ClientCommand::SetDraft {
            session_id: sid.clone(),
            text: "check   the\nfailing test  ".into(),
            client_id: Some("tab_sender_1".into()),
        })
        .expect("set identical draft");
    assert_eq!(engine.open_or_get_session(&sid).unwrap().draft_rev, 1);

    // 3. Background Agent message MUST NOT wipe the human's unsent draft.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "peer background update".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: None,
            },
            PromptOrigin::Agent {
                node_id: Some("peer-1".into()),
                session_id: Some("s-peer".into()),
                hop: 1,
                intent: Some(AgentMessageIntent::Notice),
                message_id: Some("pm_1".into()),
                in_reply_to: None,
            },
        )
        .expect("submit agent prompt");
    let snap_after_agent = engine
        .open_or_get_session(&sid)
        .expect("snapshot after agent");
    assert_eq!(snap_after_agent.draft_text, "check   the\nfailing test  ");
    assert_eq!(snap_after_agent.draft_rev, 1);

    // 4. Human message submission clears the draft and emits DraftUpdated { text: "", rev: 2 }.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "check the failing test".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: None,
            },
            PromptOrigin::Human,
        )
        .expect("submit human prompt");
    let snap_after_human = engine
        .open_or_get_session(&sid)
        .expect("snapshot after human");
    assert!(snap_after_human.draft_text.is_empty());
    assert_eq!(snap_after_human.draft_rev, 2);
    let list_after_human = engine
        .list_sessions()
        .into_iter()
        .find(|s| s.id == sid)
        .expect("session in list");
    assert!(list_after_human.draft_preview.is_none());

    // Verify DraftUpdated events were broadcast with `source_client_id` on set (rev 1)
    // and `source_client_id: None` on authoritative `submit_prompt` clear (rev 2).
    let mut seen_revs = Vec::new();
    while let Ok((_, ev)) = rx.try_recv() {
        if let ServerEvent::DraftUpdated {
            session_id,
            text,
            rev,
            source_client_id,
        } = ev
            && session_id == sid
        {
            seen_revs.push((rev, text, source_client_id));
        }
    }
    assert_eq!(
        seen_revs,
        vec![
            (
                1,
                "check   the\nfailing test  ".to_owned(),
                Some("tab_sender_1".to_owned())
            ),
            (2, String::new(), None),
        ]
    );

    // 5. Mark as unread sets manually_unread -> list_sessions reports has_unread = true,
    //    and mark_session_read clears it cleanly.
    assert!(engine.mark_session_unread(&sid).expect("mark unread"));
    assert!(
        engine
            .list_sessions()
            .into_iter()
            .find(|s| s.id == sid)
            .expect("session listed")
            .has_unread
    );
    assert!(
        !engine
            .mark_session_unread(&sid)
            .expect("mark unread idempotent")
    );
    assert!(engine.mark_session_read(&sid).expect("mark read"));
    assert!(
        !engine
            .list_sessions()
            .into_iter()
            .find(|s| s.id == sid)
            .expect("session listed")
            .has_unread
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn idempotent_message_dedup_handles_conflict_attach_replay_and_workflow_origin() {
    use workbench_proto::{PromptDelivery, PromptOrigin};

    let tmp = std::env::temp_dir().join(format!("ax-idem-msg-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();

    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.join("fake-anix");
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = tmp.join("fake-anix.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Plan),
    })
    .expect("start engine");

    let bg = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            workflow_run_id: Some("wfr-demo1".into()),
            workflow_step_key: Some("init#1".into()),
            background: true,
            ..Default::default()
        })
        .expect("create workflow session");
    let sid = bg.session_id.clone();
    assert_eq!(bg.workflow_run_id.as_deref(), Some("wfr-demo1"));
    assert_eq!(bg.workflow_step_key.as_deref(), Some("init#1"));

    // 1. First begin registers persistent `"running"` record.
    let first = engine
        .begin_idempotent_message(
            &sid,
            "fix#1",
            "fix failing test",
            Some("wfr-demo1"),
            Some("fix#1"),
        )
        .expect("begin idempotent");
    assert!(matches!(first, IdempotentMessageBegin::Proceed(_)));

    // 2. Submit workflow prompt with explicit `message_id` -> writes `Anix-Message-Id: fix#1` and updates step tag.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "fix failing test".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: Some("fix#1".into()),
                visual_ui: None,
            },
            PromptOrigin::Workflow {
                run_id: "wfr-demo1".into(),
                step: "fix#1".into(),
            },
        )
        .expect("submit workflow prompt");

    let inbox_dir = {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&sid).unwrap();
        assert_eq!(sess.meta.workflow_step_key.as_deref(), Some("fix#1"));
        sess.main_inbox_dir()
    };
    let envelopes: Vec<String> = std::fs::read_dir(inbox_dir.join("new"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect();
    assert!(
        envelopes.iter().any(|raw| {
            raw.contains("Anix-Message-Id: fix#1")
                && raw.contains("Anix-From: anix-origin:workflow|run=wfr-demo1|step=fix#1")
                && raw.contains("[Anix Workflow Message]")
        }),
        "expected Maildir envelope with explicit message-id and workflow origin: {envelopes:?}"
    );

    // 3. Same message_id with DIFFERENT text -> Conflict!
    let conflict = engine
        .begin_idempotent_message(&sid, "fix#1", "different prompt", None, None)
        .expect("conflict check");
    assert!(matches!(conflict, IdempotentMessageBegin::Conflict(_)));

    // 4. Same message_id with SAME text while worker is busy -> AttachInflight!
    let attach = engine
        .begin_idempotent_message(&sid, "fix#1", "fix failing test", None, None)
        .expect("attach check");
    assert!(matches!(attach, IdempotentMessageBegin::AttachInflight(_)));

    // 5. Finalize record when turn completes -> subsequent call returns Replay with final_text & leaf_id_after!
    let done_snap = serde_json::json!({
        "status": "done",
        "summary": "Fixed the failing unit test.",
        "last_exit_code": 0,
        "leaf_id": 7,
        "has_pending_approval": false,
        "usage": { "input_tokens": 100, "output_tokens": 42 },
    });
    let finished = engine
        .finish_idempotent_message(&sid, "fix#1", &done_snap)
        .expect("finish dedup");
    assert_eq!(finished.status, "done");
    assert_eq!(finished.leaf_id_after, Some(7));

    let replay = engine
        .begin_idempotent_message(&sid, "fix#1", "fix failing test", None, None)
        .expect("replay check");
    match replay {
        IdempotentMessageBegin::Replay(rec) => {
            assert_eq!(rec.status, "done");
            assert_eq!(
                rec.final_text.as_deref(),
                Some("Fixed the failing unit test.")
            );
            assert_eq!(rec.leaf_id_after, Some(7));
            assert_eq!(rec.exit_code, Some(0));
        }
        other => panic!("expected Replay, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn visual_ui_auto_injects_once_for_human_root_sessions_and_skips_subagents() {
    use workbench_proto::{ANIX_UI_SPEC_VERSION, PromptDelivery, PromptOrigin};

    let tmp = std::env::temp_dir().join(format!("ax-vis-ui-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();

    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.join("fake-anix");
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = tmp.join("fake-anix.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Plan),
    })
    .expect("start engine");

    let root = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            ..Default::default()
        })
        .expect("create root session");
    let root_sid = root.session_id.clone();

    // 1. First human turn with visual_ui=Some(true) injects spec v1 into Maildir payload,
    //    keeps visible timeline bubble spotless, and persists visual_ui_spec_version=1.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: root_sid.clone(),
                worker_id: Some("main".into()),
                text: "Build a mortgage calculator".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(true),
            },
            PromptOrigin::Human,
        )
        .expect("turn 1");

    let (inbox_dir, ver1, bubble_text) = {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&root_sid).unwrap();
        let last_text = sess
            .timeline
            .items()
            .iter()
            .rev()
            .find_map(|it| match &it.kind {
                workbench_proto::TimelineItemKind::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        (
            sess.main_inbox_dir(),
            sess.meta.visual_ui_spec_version,
            last_text,
        )
    };
    assert_eq!(ver1, ANIX_UI_SPEC_VERSION);
    assert_eq!(bubble_text, "Build a mortgage calculator");

    let read_envelopes = |dir: &std::path::Path| -> Vec<String> {
        let mut out = Vec::new();
        for sub in ["new", "cur"] {
            if let Ok(rd) = std::fs::read_dir(dir.join(sub)) {
                let mut paths: Vec<_> = rd.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    if let Ok(s) = std::fs::read_to_string(&p) {
                        out.push(s);
                    }
                }
            }
        }
        out
    };
    let env1 = read_envelopes(&inbox_dir);
    assert_eq!(env1.len(), 1);
    assert!(env1[0].contains(&format!("<anix-ui-spec v=\"{ANIX_UI_SPEC_VERSION}\">")));
    assert!(env1[0].contains("Build a mortgage calculator"));

    // 2. Second human turn with visual_ui=Some(true) does NOT re-inject spec.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: root_sid.clone(),
                worker_id: Some("main".into()),
                text: "Add 15-year comparison".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(true),
            },
            PromptOrigin::Human,
        )
        .expect("turn 2");

    let env2 = read_envelopes(&inbox_dir);
    assert_eq!(env2.len(), 2);
    let second = env2
        .iter()
        .find(|s| s.contains("Add 15-year comparison"))
        .expect("second envelope");
    assert!(!second.contains("<anix-ui-spec"));

    // 3. Disabling Visual UI sends one-line v="0" override and resets version to 0.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: root_sid.clone(),
                worker_id: Some("main".into()),
                text: "Plain text only now".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("turn 3");

    let ver3 = {
        let guard = engine.lock_inner();
        guard
            .host
            .session(&root_sid)
            .unwrap()
            .meta
            .visual_ui_spec_version
    };
    assert_eq!(ver3, 0);
    let env3 = read_envelopes(&inbox_dir);
    let third = env3
        .iter()
        .find(|s| s.contains("Plain text only now"))
        .expect("third envelope");
    assert!(third.contains("<anix-ui-spec v=\"0\">"));

    // 4. Delegated subagent sessions NEVER receive visual UI spec even if requested.
    let child = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            parent_session_id: Some(root_sid.clone()),
            delegated_by: Some("mcp:anix".into()),
            background: true,
            ..Default::default()
        })
        .expect("create subagent session");
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: child.session_id.clone(),
                worker_id: Some("main".into()),
                text: "Run cargo test".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(true),
            },
            PromptOrigin::Human,
        )
        .expect("child prompt");
    let (child_inbox, child_ver) = {
        let guard = engine.lock_inner();
        let sess = guard.host.session(&child.session_id).unwrap();
        (sess.main_inbox_dir(), sess.meta.visual_ui_spec_version)
    };
    assert_eq!(child_ver, 0);
    let child_envs = read_envelopes(&child_inbox);
    assert!(child_envs.iter().all(|s| !s.contains("<anix-ui-spec")));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn incremental_mention_injects_plugin_and_skill_once_with_per_turn_refs() {
    use workbench_proto::{PromptDelivery, PromptOrigin};

    let tmp = std::env::temp_dir().join(format!("anix-ctx-inj-{}", uuid::Uuid::new_v4()));
    let bin_dir = tmp.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt as _;
        let p = bin_dir.join("anix");
        std::fs::write(&p, "#!/bin/sh\nsleep 2\n").unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = bin_dir.join("anix.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("start engine");

    // Seed an external POSIX plugin (`demo-tree`) + PeerStore record inside engine's isolated dirs.
    let plug_dir = engine.plugins_dir().join("demo-tree");
    std::fs::create_dir_all(&plug_dir).unwrap();
    std::fs::write(
        plug_dir.join("manifest.json"),
        r#"{
          "id": "demo-tree",
          "name": "Demo Tree",
          "version": "1.0.0",
          "context": "SKILL.md",
          "mention": { "prefix": "dtree", "namespace": "demo_tree", "key_prefix": "node/" },
          "namespaces": ["demo_tree"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        plug_dir.join("SKILL.md"),
        "Use `anix-agent store put demo_tree` to update nodes.",
    )
    .unwrap();
    let store = workbench_core::peer_store::PeerStore::open(engine.peer_store_dir());
    store
        .put_record(
            "demo_tree",
            "node/anix/feat-a",
            "local",
            serde_json::json!({ "title": "Feature A", "status": "in_progress" }),
        )
        .unwrap();
    store
        .put_record(
            "demo_tree",
            "node/anix/feat-b",
            "local",
            serde_json::json!({ "title": "Feature B", "status": "planned" }),
        )
        .unwrap();

    let read_envelopes = |inbox: &Path| -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(inbox.join("new")) {
            for ent in rd.flatten() {
                if let Ok(raw) = std::fs::read_to_string(ent.path()) {
                    out.push(raw);
                }
            }
        }
        out
    };

    let created = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            ..Default::default()
        })
        .expect("create root");
    let sid = created.session_id;

    // Turn 1: No mention -> compact `core:anix-plugins` catalog IS injected once so agents
    // passively discover installed plugins, while heavy SKILL.md (`plugin:demo-tree`) stays deferred.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "Hello plain chat".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .unwrap();
    let inbox = {
        let g = engine.lock_inner();
        g.host.session(&sid).unwrap().main_inbox_dir()
    };
    let e1 = read_envelopes(&inbox)
        .into_iter()
        .find(|s| s.contains("Hello plain chat"))
        .unwrap();
    assert!(e1.contains("<anix-ctx id=\"core:anix-plugins\""));
    assert!(e1.contains("`demo-tree`"));
    assert!(e1.contains("anix-agent plugin info demo-tree"));
    assert!(!e1.contains("<anix-ctx id=\"plugin:demo-tree\""));
    assert!(!e1.contains("<anix-ref"));

    // Turn 2: First `@dtree:anix/feat-a` injects plugin SKILL.md ONCE + attaches feat-a `<anix-ref>`
    // without re-injecting the unchanged `core:anix-plugins` catalog.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "Finish @dtree:anix/feat-a please".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .unwrap();
    let e2 = read_envelopes(&inbox)
        .into_iter()
        .find(|s| s.contains("Finish @dtree:anix/feat-a please"))
        .unwrap();
    assert!(!e2.contains("<anix-ctx id=\"core:anix-plugins\""));
    assert!(e2.contains("<anix-ctx id=\"plugin:demo-tree\""));
    assert!(e2.contains("Use `anix-agent store put demo_tree`"));
    assert!(e2.contains("<anix-ref id=\"dtree:anix/feat-a\">"));
    assert!(e2.contains("Feature A"));

    // Queued display text remains spotless (never exposes `<anix-ctx>` or `<anix-ref>`).
    let snap = engine
        .get_session_snapshot_no_focus(&sid, Default::default())
        .unwrap();
    assert!(
        snap.workers.iter().any(|w| {
            w.queued_prompts
                .iter()
                .any(|q| q.text == "Finish @dtree:anix/feat-a please")
        }) || snap.timeline.items.iter().any(|it| matches!(
            &it.kind,
            workbench_proto::TimelineItemKind::UserMessage { text, .. }
                if text == "Finish @dtree:anix/feat-a please"
        ))
    );

    // Turn 3: Second `@dtree:anix/feat-b` skips plugin SKILL.md (already injected!) and ONLY attaches feat-b `<anix-ref>`.
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "Now inspect @dtree:anix/feat-b".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .unwrap();
    let e3 = read_envelopes(&inbox)
        .into_iter()
        .find(|s| s.contains("Now inspect @dtree:anix/feat-b"))
        .unwrap();
    assert!(
        !e3.contains("<anix-ctx id=\"plugin:demo-tree\""),
        "plugin SKILL.md must not re-inject on subsequent mention"
    );
    assert!(e3.contains("<anix-ref id=\"dtree:anix/feat-b\">"));
    assert!(e3.contains("Feature B"));

    // Opt-in `auto_context: true` injects bounded SKILL.md automatically on Turn 1 of a fresh session.
    let auto_dir = engine.plugins_dir().join("auto-helper");
    std::fs::create_dir_all(&auto_dir).unwrap();
    std::fs::write(
        auto_dir.join("manifest.json"),
        r#"{
          "id": "auto-helper",
          "name": "Auto Helper",
          "version": "1.0.0",
          "context": "SKILL.md",
          "auto_context": true
        }"#,
    )
    .unwrap();
    std::fs::write(
        auto_dir.join("SKILL.md"),
        "Auto-injected plugin rule: run `anix-agent plugin run auto-helper`.",
    )
    .unwrap();

    let created2 = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            ..Default::default()
        })
        .expect("create second root");
    let sid2 = created2.session_id;
    engine
        .submit_prompt(
            PromptSubmission {
                session_id: sid2.clone(),
                worker_id: Some("main".into()),
                text: "Do something without mention".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .unwrap();
    let inbox2 = {
        let g = engine.lock_inner();
        g.host.session(&sid2).unwrap().main_inbox_dir()
    };
    let e_auto = read_envelopes(&inbox2)
        .into_iter()
        .find(|s| s.contains("Do something without mention"))
        .unwrap();
    assert!(e_auto.contains("<anix-ctx id=\"core:anix-plugins\""));
    assert!(e_auto.contains("<anix-ctx id=\"plugin:auto-helper\""));
    assert!(e_auto.contains("Auto-injected plugin rule"));

    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&plug_dir);
    let _ = std::fs::remove_dir_all(&auto_dir);
}

#[test]
fn bot_mention_extra_refs_attach_cleanly_without_exposing_in_display() {
    use workbench_proto::{PromptDelivery, PromptOrigin, TimelineItemKind};

    let tmp = std::env::temp_dir().join(format!("anix-bot-mention-{}", uuid::Uuid::new_v4()));
    let bin_dir = tmp.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt as _;
        let p = bin_dir.join("anix");
        std::fs::write(&p, "#!/bin/sh\nsleep 2\n").unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = bin_dir.join("anix.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("start engine");
    let created = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            ..Default::default()
        })
        .expect("create root session");
    let sid = created.session_id;

    let bot_ref_json = serde_json::json!({
        "kind": "bot",
        "bot_id": "main",
        "name": "主助手",
        "host_node": "debian-dev",
        "session_id": "s-04eef8804b",
        "how_to_contact": {
            "mcp_send_id": "debian-dev:s-04eef8804b"
        }
    })
    .to_string();

    engine
        .submit_prompt_tracked_with_refs(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "让@main 帮我盯一下今天的构建".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
            vec![("main".into(), bot_ref_json)],
            true,
        )
        .expect("submit with remote bot ref");

    let inbox = {
        let g = engine.lock_inner();
        g.host.session(&sid).unwrap().main_inbox_dir()
    };
    let envelopes = std::fs::read_dir(inbox.join("new"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect::<Vec<_>>();
    assert_eq!(envelopes.len(), 1);
    assert!(envelopes[0].contains("<anix-ref id=\"main\">"));
    assert!(envelopes[0].contains("debian-dev:s-04eef8804b"));
    assert!(envelopes[0].contains("让@main 帮我盯一下今天的构建"));

    // Display timeline item must remain clean (never leaking raw `<anix-ref>`).
    let snap = engine
        .get_session_snapshot_no_focus(&sid, Default::default())
        .unwrap();
    assert!(
        snap.workers.iter().any(|w| {
            w.queued_prompts
                .iter()
                .any(|q| q.text == "让@main 帮我盯一下今天的构建")
        }) || snap.timeline.items.iter().any(|it| matches!(
            &it.kind,
            TimelineItemKind::UserMessage { text, .. }
                if text == "让@main 帮我盯一下今天的构建"
        ))
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn inflight_checkpoint_writes_on_busy_clears_on_interrupt_and_stamps_on_shutdown() {
    use workbench_core::inflight::{
        InflightResumeCarry, InflightShutdownReason, load_inflight_turn,
    };
    use workbench_proto::{PromptDelivery, PromptOrigin};

    let tmp = std::env::temp_dir().join(format!(
        "anix-engine-inflight-{}",
        Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let fake_anix = tmp.join("fake-anix.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &fake_anix,
            "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 30\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_anix).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_anix, perms).unwrap();
    }

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Auto),
    })
    .expect("start engine");
    let created = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            ..Default::default()
        })
        .expect("create session");
    let sid = created.session_id;
    let session_dir = engine
        .session_meta_on_disk_or_open(&sid)
        .expect("session meta")
        .0;

    // 1. Submitting a prompt atomically writes `inflight.json` and surfaces in `drain_status()`.
    let out1 = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "Run long benchmark sweep".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: Some("turn_live_001".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("submit turn 1");
    assert_eq!(out1.message_id, "turn_live_001");

    let saved = load_inflight_turn(&session_dir).expect("inflight.json written");
    assert_eq!(saved.turn_id, "turn_live_001");
    assert_eq!(saved.session_id, sid);
    assert_eq!(saved.resume_attempts, 0);
    assert!(!saved.interrupted_by_user);
    assert_eq!(saved.prompt_summary, "Run long benchmark sweep");

    // 2. Drain mode toggle + busy session reporting.
    assert!(!engine.is_draining());
    let st_on = engine.set_draining(true);
    assert!(st_on.draining);
    assert!(st_on.drain_since_unix.is_some());
    assert_eq!(st_on.busy_count, 1);
    assert_eq!(st_on.busy_sessions[0].session_id, sid);
    assert_eq!(
        st_on.busy_sessions[0].turn_id.as_deref(),
        Some("turn_live_001")
    );
    let st_off = engine.set_draining(false);
    assert!(!st_off.draining);
    assert!(st_off.drain_since_unix.is_none());

    // 3. Per-session `auto_resume` opt-out persists cleanly.
    assert_eq!(
        engine.set_session_auto_resume(&sid, Some(false)).unwrap(),
        Some(false)
    );
    assert_eq!(engine.session_inflight_info(&sid).1, Some(false));
    assert_eq!(engine.set_session_auto_resume(&sid, None).unwrap(), None);

    // 4. Guardrail #3: User `Interrupt` immediately clears `inflight.json` so restart never resumes.
    engine
        .execute_command(ClientCommand::Interrupt {
            session_id: sid.clone(),
            worker_id: Some("main".into()),
        })
        .expect("interrupt");
    assert!(
        load_inflight_turn(&session_dir).is_none(),
        "user interrupt must clear inflight.json"
    );

    // 5. Carried-over resume preserves original `turn_id` + `resume_attempts`, and `Engine::shutdown()`
    //    stamps `DaemonRestart` & `interrupted_at_unix` BEFORE tearing down workers.
    let carry = InflightResumeCarry {
        turn_id: "turn_orig_999".into(),
        resume_attempts: 1,
        prompt_summary: "Original benchmark task".into(),
        started_at_unix: 1_700_000_000,
        started_at: "2026-12-28T00:00:00Z".into(),
        bot_id: None,
    };
    engine
        .submit_prompt_with_resume_carry(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "Previous turn interrupted; verify and continue.".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: Some("resume_msg_ignored".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Workflow {
                run_id: "system:inflight_resume".into(),
                step: "turn_orig_999:1".into(),
            },
            Some(carry),
        )
        .expect("submit resumed turn");

    engine.shutdown();

    let after_shutdown = load_inflight_turn(&session_dir)
        .expect("Engine::shutdown() must preserve & stamp busy inflight.json");
    assert_eq!(after_shutdown.turn_id, "turn_orig_999");
    assert_eq!(after_shutdown.resume_attempts, 1);
    assert_eq!(after_shutdown.prompt_summary, "Original benchmark task");
    assert_eq!(
        after_shutdown.shutdown_reason,
        Some(InflightShutdownReason::DaemonRestart)
    );
    assert!(after_shutdown.interrupted_at_unix.is_some());

    if let Some(proj_root) = session_dir.parent() {
        let _ = std::fs::remove_dir_all(proj_root);
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn human_submit_bumps_empty_draft_rev_blocks_late_set_draft_and_dedups_client_message_id() {
    use workbench_proto::{PromptDelivery, PromptOrigin};

    let tmp = std::env::temp_dir().join(format!(
        "anix_draft_dedup_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp).expect("mkdir tmp");
    #[cfg(unix)]
    let fake_anix = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.join("fake-anix");
        std::fs::write(&p, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_anix = {
        let p = tmp.join("fake-anix.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        p
    };

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("start engine");
    let mut rx = engine.subscribe_events();
    let sid = engine.active_session_id();

    // 1. Submitting when draft_text is ALREADY empty MUST still bump draft_rev (0 -> 1)
    //    and broadcast DraftUpdated { text: "", rev: 1 }.
    assert_eq!(engine.open_or_get_session(&sid).unwrap().draft_rev, 0);
    let out1 = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "hello dedup world".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: Some("cm_retry_001".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("first submit succeeds");
    assert!(!out1.deduplicated);
    assert_eq!(out1.message_id, "cm_retry_001");

    let snap1 = engine.open_or_get_session(&sid).unwrap();
    assert_eq!(snap1.draft_rev, 1);
    assert!(snap1.draft_text.is_empty());

    // 2. Late SetDraft arriving right after submit with the exact same text (racing onBlur) is ignored.
    engine
        .execute_command(ClientCommand::SetDraft {
            session_id: sid.clone(),
            text: "hello dedup world ".into(),
            client_id: Some("tab_sender_2".into()),
        })
        .expect("late set_draft ignored cleanly");
    let snap2 = engine.open_or_get_session(&sid).unwrap();
    assert!(snap2.draft_text.is_empty());
    assert_eq!(snap2.draft_rev, 1);

    // 3. Re-submitting the exact same client_message_id atomically deduplicates without adding a second timeline item.
    let user_msgs_before = snap2
        .timeline
        .items
        .iter()
        .filter(|it| matches!(it.kind, workbench_proto::TimelineItemKind::UserMessage { .. }))
        .count();
    let out2 = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "hello dedup world".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: Some("cm_retry_001".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("duplicate submit returns deduplicated ok");
    assert!(out2.deduplicated);
    assert_eq!(out2.message_id, "cm_retry_001");

    let snap3 = engine.open_or_get_session(&sid).unwrap();
    let user_msgs_after = snap3
        .timeline
        .items
        .iter()
        .filter(|it| matches!(it.kind, workbench_proto::TimelineItemKind::UserMessage { .. }))
        .count();
    assert_eq!(user_msgs_after, user_msgs_before);
    assert!(snap3.draft_text.is_empty());

    let mut saw_clear_rev1 = false;
    while let Ok((_, ev)) = rx.try_recv() {
        if let ServerEvent::DraftUpdated {
            session_id,
            text,
            rev,
            source_client_id,
        } = ev
            && session_id == sid
            && text.is_empty()
            && rev == 1
            && source_client_id.is_none()
        {
            saw_clear_rev1 = true;
        }
    }
    assert!(
        saw_clear_rev1,
        "expected authoritative DraftUpdated(text='', rev=1, source_client_id=None) broadcast"
    );

    engine.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn bot_pure_merges_legacy_messages_streams_bot_say_and_chains_rollover_history() {
    use workbench_core::bots::{BotMessage, BotMessageKind, BotSpec, BotStore};
    use workbench_proto::{
        CreateSessionRequest, PromptOrigin, SnapshotOptions, TimelineItemKind, TimelinePatch,
        TimelineView, filter_server_event_for_view,
    };

    let tmp = std::env::temp_dir().join(format!("ax-bot-pure-{}", Uuid::new_v4().simple()));
    let fake_anix = tmp.join("fake-anix.sh");
    std::fs::create_dir_all(&tmp).unwrap();
    let bots_root = tmp.join("bots");
    let bot_store = BotStore::open(bots_root);

    std::fs::write(&fake_anix, "#!/bin/sh\nsleep 0.05\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_anix, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("engine init");

    // 1. Create shift 1 session (`s1`) for bot `curator` with mixed workflow/tool/human/steer items.
    let s1 = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            title: Some("[bot] Curator".into()),
            source: Some("bot:curator".into()),
            ..Default::default()
        })
        .expect("create s1");
    let s1_id = s1.session_id.clone();

    let mut spec = BotSpec::new("curator", "Curator").expect("bot spec");
    spec.session_id = Some(s1_id.clone());
    bot_store.save(&spec).unwrap();

    // Populate s1 timeline directly: workflow wake + tool + human prompt + steered human prompt.
    {
        let mut guard = engine.lock_inner();
        let sess = guard.host.session_mut(&s1_id).unwrap();
        sess.timeline.push_user_message_with_origin(
            "main",
            "[Bot Wakeup Event] cron tick",
            Some(PromptOrigin::Workflow {
                run_id: "bot:curator".into(),
                step: "ev_0".into(),
            }),
            false,
            Vec::new(),
        );
        sess.timeline
            .on_tool_start("main", "tc-hidden", "msh", "ls /shared", None);
        sess.timeline.on_tool_end("main", "tc-hidden", 0, 1, 8);
        sess.timeline.push_user_message_with_origin(
            "main",
            "steered question in shift 1",
            Some(PromptOrigin::Human),
            true,
            Vec::new(),
        );
    }

    // Push a native `BotSay` on `s1` and verify live WS broadcast + dedup!
    let mut rx = engine.subscribe_events();
    let mut native_s1_say = BotMessage::new(
        "curator",
        BotMessageKind::Proactive,
        "native bot say in shift 1",
    );
    native_s1_say.id = "bm_native_s1".into();
    native_s1_say.session_id = Some(s1_id.clone());
    assert!(engine.push_bot_say(&s1_id, &native_s1_say).unwrap());
    // Duplicate push must return Ok(false) and not duplicate.
    assert!(!engine.push_bot_say(&s1_id, &native_s1_say).unwrap());

    // Confirm broadcast included BotSay patch, and BotPure filter passes BotSay while dropping hidden tools.
    let mut saw_bot_say_broadcast = false;
    while let Ok((_, ev)) = rx.try_recv() {
        if let Some(ServerEvent::TimelinePatches {
            session_id,
            patches,
        }) = filter_server_event_for_view(ev, TimelineView::BotPure)
            && session_id == s1_id
            && patches.iter().any(|p| {
                matches!(
                    p,
                    TimelinePatch::Append { item }
                        if matches!(&item.kind, TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_native_s1")
                )
            })
        {
            saw_bot_say_broadcast = true;
        }
    }
    assert!(saw_bot_say_broadcast, "expected live BotSay TimelinePatches broadcast");

    // 2. Rollover to shift 2 (`s2`) linked to `s1` via `push_bot_rollover`!
    let s2 = engine
        .create_session(CreateSessionRequest {
            cwd: Some(tmp.display().to_string()),
            title: Some("[bot] Curator".into()),
            source: Some("bot:curator".into()),
            ..Default::default()
        })
        .expect("create s2");
    let s2_id = s2.session_id.clone();
    engine
        .push_bot_rollover(&s2_id, &s1_id, Some("Shift 2 handoff".into()))
        .expect("push rollover");

    {
        let mut guard = engine.lock_inner();
        let sess2 = guard.host.session_mut(&s2_id).unwrap();
        sess2.timeline.push_user_message_with_origin(
            "main",
            "hello shift 2",
            Some(PromptOrigin::Human),
            false,
            Vec::new(),
        );
    }
    let mut s2_say = BotMessage::new("curator", BotMessageKind::Proactive, "welcome to shift 2");
    s2_say.id = "bm_native_s2".into();
    s2_say.session_id = Some(s2_id.clone());
    assert!(engine.push_bot_say(&s2_id, &s2_say).unwrap());

    // Ensure `messages.jsonl` does NOT exist at all — proving `BotPure` runs 100% off
    // `timeline.jsonl` + `prev_session_id` chain with ZERO `messages.jsonl` dependency!
    assert!(!tmp.join("bots/curator/messages.jsonl").exists());

    // 3. Query `BotPure` snapshot on `s2` with `limit_items = 3`:
    // Total across [s1 (steer + native_s1 = 2)] + [s2 (rollover + hello + native_s2 = 3)] = 5!
    let snap = engine
        .build_bot_pure_snapshot(
            &s2_id,
            SnapshotOptions {
                limit_turns: Some(1),
                limit_items: Some(3),
                slim: true,
                view: TimelineView::BotPure,
            },
        )
        .expect("bot_pure snapshot");
    assert_eq!(snap.view, TimelineView::BotPure);
    assert_eq!(snap.total_items, 5);
    assert!(snap.truncated);
    assert_eq!(snap.items.len(), 3);
    assert!(matches!(
        &snap.items[0].kind,
        TimelineItemKind::BotRollover { from_session_id, .. } if from_session_id == &s1_id
    ));
    assert!(matches!(
        &snap.items[1].kind,
        TimelineItemKind::UserMessage { text, .. } if text == "hello shift 2"
    ));
    assert!(matches!(
        &snap.items[2].kind,
        TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_native_s2"
    ));

    // 4. Chain-paginate backwards across the rollover boundary into `s1` (and check NO duplicates)!
    let page1 = engine
        .get_bot_pure_history(
            &s2_id,
            Some(&snap.items[0].id),
            SnapshotOptions {
                limit_turns: None,
                limit_items: Some(3),
                slim: true,
                view: TimelineView::BotPure,
            },
        )
        .expect("page 1 across rollover");
    assert_eq!(page1.total_items, 5);
    assert!(!page1.has_more);
    assert_eq!(page1.items.len(), 2);
    assert!(matches!(
        &page1.items[0].kind,
        TimelineItemKind::UserMessage { text, steering: true, .. } if text == "steered question in shift 1"
    ));
    assert!(matches!(
        &page1.items[1].kind,
        TimelineItemKind::BotSay { message_id, .. } if message_id == "bm_native_s1"
    ));

    engine.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn direct_steer_commits_to_timeline_immediately_and_handles_race_and_mixed_queue() {
    use workbench_core::worker::{WorkerEvent, WorkerMessage};
    use workbench_proto::{CreateSessionRequest, PromptDelivery, PromptOrigin, TimelineItemKind};

    let tmp = std::env::temp_dir().join(format!("anix-engine-steer-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();
    let fake_anix = tmp.join("fake-anix.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &fake_anix,
            "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 30\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_anix).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_anix, perms).unwrap();
    }

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Auto),
    })
    .expect("start engine");
    let created = engine
        .create_session(CreateSessionRequest {
            title: Some("Steer Direct Test".into()),
            cwd: Some(tmp.to_string_lossy().into_owned()),
            policy: Some(ApprovalPolicy::Auto),
            ..Default::default()
        })
        .expect("create session");
    let sid = created.session_id;

    // Submit initial idle turn so `main` worker spawns cleanly, then mark native steer supported
    // and simulate an active running turn.
    let first = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "initial busy turn".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("first turn");
    assert!(!first.queued);

    let inst_id = {
        let mut g = engine.lock_inner();
        let sess = g.host.session_mut(&sid).unwrap();
        sess.capabilities.supports_native_steer = true;
        let w = sess.workers.get_mut("main").unwrap();
        w.handle.busy = true;
        w.active_cycle_running = true;
        w.awaiting_user_cycle = false;
        w.handle.instance_id
    };

    // Case 1: Busy `PromptDelivery::Steer` commits immediately into Timeline, bypasses `queued_prompts`,
    // records `msg_id` in `in_flight_steers`, and returns `queued == false`.
    let steer1 = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "steer right now".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Steer,
                message_id: Some("cm_steer_1".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("submit direct steer");
    assert!(!steer1.queued, "direct Steer must return queued=false");

    {
        let g = engine.lock_inner();
        let sess = g.host.session(&sid).unwrap();
        let w = sess.workers.get("main").unwrap();
        assert!(
            w.queued_prompts.is_empty(),
            "direct Steer must never enter queued_prompts"
        );
        assert_eq!(w.in_flight_steers, vec![steer1.message_id.clone()]);
        assert!(w.has_pending_inbox_prompts());
        let steered_msgs: Vec<_> = sess
            .timeline
            .items()
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, steering, .. }
                    if text == "steer right now" =>
                {
                    Some(*steering)
                }
                _ => None,
            })
            .collect();
        assert_eq!(steered_msgs, vec![true]);
    }
    // Snapshot exposes 0 queued prompts to UI.
    let snap_before_ack = engine
        .get_session_snapshot_no_focus(&sid, Default::default())
        .unwrap();
    assert!(snap_before_ack.workers[0].queued_prompts.is_empty());

    // Worker confirms `InboxSteered` -> clears `in_flight_steers`, zero duplicate UserMessage!
    engine.handle_worker_message_inner(
        &sid,
        WorkerMessage {
            instance_id: inst_id,
            event: WorkerEvent::InboxSteered {
                worker_id: "main".into(),
                count: 1,
                message_ids: vec![steer1.message_id.clone()],
            },
        },
        None,
    );
    {
        let g = engine.lock_inner();
        let sess = g.host.session(&sid).unwrap();
        let w = sess.workers.get("main").unwrap();
        assert!(w.in_flight_steers.is_empty());
        assert!(!w.awaiting_user_cycle);
        let count = sess
            .timeline
            .items()
            .iter()
            .filter(|it| {
                matches!(&it.kind, TimelineItemKind::UserMessage { text, .. } if text == "steer right now")
            })
            .count();
        assert_eq!(count, 1, "InboxSteered must not duplicate steer UserMessage");
    }

    // Case 2: Fallback race — busy `Steer` submitted, previous cycle ends BEFORE `poll_steer`
    // consumes it, and next `CycleStart` picks it up -> clears `in_flight_steers`, no duplicate!
    let steer_race = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "steer right at cycle end".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Steer,
                message_id: Some("cm_steer_race".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("submit race steer");
    assert!(!steer_race.queued);
    engine.handle_worker_message_inner(
        &sid,
        WorkerMessage {
            instance_id: inst_id,
            event: WorkerEvent::CycleEnd {
                worker_id: "main".into(),
                cycle_id: 1,
                source: "inbox".into(),
                reason: "done".into(),
                exit_code: 0,
                turns: 1,
                cycle_usage: None,
                session_usage: None,
                session_cost_usd: None,
                context: None,
                leaf_id: None,
            },
        },
        None,
    );
    // CycleEnd must NOT prematurely clear `in_flight_steers` — session still stays busy!
    assert!(engine.session_live_state(&sid).1);
    {
        let g = engine.lock_inner();
        let w = g.host.session(&sid).unwrap().workers.get("main").unwrap();
        assert_eq!(w.in_flight_steers, vec![steer_race.message_id.clone()]);
    }
    engine.handle_worker_message_inner(
        &sid,
        WorkerMessage {
            instance_id: inst_id,
            event: WorkerEvent::CycleStart {
                worker_id: "main".into(),
                cycle_id: 2,
                source: "inbox".into(),
            },
        },
        None,
    );
    {
        let g = engine.lock_inner();
        let sess = g.host.session(&sid).unwrap();
        let w = sess.workers.get("main").unwrap();
        assert!(w.in_flight_steers.is_empty());
        let count = sess
            .timeline
            .items()
            .iter()
            .filter(|it| {
                matches!(&it.kind, TimelineItemKind::UserMessage { text, .. } if text == "steer right at cycle end")
            })
            .count();
        assert_eq!(count, 1, "fallback CycleStart must not duplicate steer UserMessage");
    }

    // Case 3: Mixed Queue + Direct Steer — Queue stays in `queued_prompts`, Direct Steer goes
    // straight to Timeline; `InboxSteered` for steer_id leaves Queue untouched in `queued_prompts`!
    let queued_msg = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "queued follow-up message".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Queue,
                message_id: Some("cm_queue_mix".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("submit queued");
    assert!(queued_msg.queued);

    let steer_mix = engine
        .submit_prompt_tracked(
            PromptSubmission {
                session_id: sid.clone(),
                worker_id: Some("main".into()),
                text: "urgent mid-turn steer".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: PromptDelivery::Steer,
                message_id: Some("cm_steer_mix".into()),
                visual_ui: Some(false),
            },
            PromptOrigin::Human,
        )
        .expect("submit mixed steer");
    assert!(!steer_mix.queued);

    engine.handle_worker_message_inner(
        &sid,
        WorkerMessage {
            instance_id: inst_id,
            event: WorkerEvent::InboxSteered {
                worker_id: "main".into(),
                count: 1,
                message_ids: vec![steer_mix.message_id.clone()],
            },
        },
        None,
    );
    {
        let g = engine.lock_inner();
        let sess = g.host.session(&sid).unwrap();
        let w = sess.workers.get("main").unwrap();
        assert!(w.in_flight_steers.is_empty());
        assert_eq!(w.queued_prompts.len(), 1);
        assert_eq!(w.queued_prompts[0].id, queued_msg.message_id);
        assert_eq!(w.queued_prompts[0].display, "queued follow-up message");
        let urgent_count = sess
            .timeline
            .items()
            .iter()
            .filter(|it| {
                matches!(&it.kind, TimelineItemKind::UserMessage { text, steering: true, .. } if text == "urgent mid-turn steer")
            })
            .count();
        assert_eq!(urgent_count, 1);
        let queued_in_timeline = sess.timeline.items().iter().any(|it| {
            matches!(&it.kind, TimelineItemKind::UserMessage { text, .. } if text == "queued follow-up message")
        });
        assert!(!queued_in_timeline, "queued item must remain in queued_prompts until next cycle");
    }

    engine.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn hot_sessions_filter_keeps_live_bot_48h_and_floor_8_while_trimming_old_human_tail() {
    use workbench_proto::unix_secs_to_rfc3339 as format_rfc3339_unix;

    let now_unix = workbench_proto::parse_rfc3339_unix("2026-12-28T12:00:00Z").unwrap() as u64;
    let mk = |id: &str, age_hours: u64| SessionListItem {
        id: id.into(),
        title: format!("Session {id}"),
        cwd: "/work/proj".into(),
        is_current_project: true,
        created_at: format_rfc3339_unix((now_unix - age_hours * 3600) as i64),
        updated_at: format_rfc3339_unix((now_unix - age_hours * 3600) as i64),
        model: None,
        provider: None,
        acp_profile: None,
        acp_session_id: None,
        import_source: None,
        parent_session_id: None,
        parent_node: None,
        delegated_by: None,
        workspace_mode: None,
        policy: Some(ApprovalPolicy::Auto),
        acp_mode: None,
        worktree_branch: None,
        worktree_repo_root: None,
        workflow_run_id: None,
        workflow_step_key: None,
        source: None,
        muted_in_sidebar: false,
        turn_count: 2,
        is_open: false,
        is_busy: false,
        has_unread: false,
        has_pending_approval: false,
        has_pending_elicitation: false,
        last_preview: None,
        draft_preview: None,
        active_activity: None,
    };

    // Case 1: 100 dormant >48h human sessions + 2 recent (<48h) human + 6 protected old flags
    //         + 2 old bot sessions + 1 cold old subagent + 1 recent (<24h) subagent.
    let mut items: Vec<SessionListItem> = Vec::new();
    // 100 old (>48h) dormant human sessions inserted in deliberately non-monotonic order
    // (age 72h .. 171h; newest 6 are old-000 .. old-005).
    for i in (0..100).rev() {
        items.push(mk(&format!("old-{i:03}"), 72 + i as u64));
    }
    // 2 recent (<48h) cold human sessions -> floor of 8 needs 6 newest old human sessions!
    items.push(mk("recent-1", 10));
    items.push(mk("recent-2", 40));

    // 6 old (>48h) human sessions protected by live/actionable flags:
    let mut s_open = mk("flag-open", 300);
    s_open.is_open = true;
    let mut s_busy = mk("flag-busy", 300);
    s_busy.is_busy = true;
    let mut s_unread = mk("flag-unread", 300);
    s_unread.has_unread = true;
    let mut s_approval = mk("flag-approval", 300);
    s_approval.has_pending_approval = true;
    let mut s_elicit = mk("flag-elicit", 300);
    s_elicit.has_pending_elicitation = true;
    let mut s_draft = mk("flag-draft", 300);
    s_draft.draft_preview = Some("wip draft".into());
    items.extend([s_open, s_busy, s_unread, s_approval, s_elicit, s_draft]);

    // 2 old Bot-associated sessions (`source` or `workflow_run_id` starting with `bot:`):
    let mut bot_src = mk("bot-by-source", 500);
    bot_src.source = Some("bot:ops".into());
    let mut bot_wf = mk("bot-by-wf", 500);
    bot_wf.workflow_run_id = Some("bot:ops".into());
    items.extend([bot_src, bot_wf]);

    // Subagents: cold (>24h) excluded; recent (<24h) and draft-bearing kept.
    let mut sub_cold = mk("sub-cold", 36);
    sub_cold.parent_session_id = Some("old-000".into());
    let mut sub_recent = mk("sub-recent", 12);
    sub_recent.parent_session_id = Some("old-000".into());
    let mut sub_draft = mk("sub-draft", 200);
    sub_draft.delegated_by = Some("codex".into());
    sub_draft.draft_preview = Some("draft".into());
    items.extend([sub_cold, sub_recent, sub_draft]);

    let hot = filter_hot_sessions(items, now_unix);
    let hot_ids: HashSet<String> = hot.iter().map(|s| s.id.clone()).collect();

    // Expected: 6 flag + 2 bot + 2 active subagents + 2 recent (<48h) + 6 padded old = 18 total.
    assert_eq!(hot.len(), 18, "expected 18 hot sessions, got {hot_ids:?}");
    for must_keep in [
        "recent-1",
        "recent-2",
        "flag-open",
        "flag-busy",
        "flag-unread",
        "flag-approval",
        "flag-elicit",
        "flag-draft",
        "bot-by-source",
        "bot-by-wf",
        "sub-recent",
        "sub-draft",
        "old-000",
        "old-001",
        "old-002",
        "old-003",
        "old-004",
        "old-005",
    ] {
        assert!(hot_ids.contains(must_keep), "missing hot session {must_keep}");
    }
    assert!(!hot_ids.contains("sub-cold"), "cold >24h subagent must be dropped");
    assert!(!hot_ids.contains("old-006"), "7th older cold human must be trimmed");
    assert!(!hot_ids.contains("old-099"), "oldest cold human must be trimmed");

    // Case 2: >= 8 recent (<48h) cold human sessions -> keep ALL recent, pad 0 older sessions.
    let mut plenty_recent: Vec<SessionListItem> = (0..10)
        .map(|i| mk(&format!("r-{i:02}"), 1 + i as u64))
        .collect();
    for i in 0..25 {
        plenty_recent.push(mk(&format!("o-{i:02}"), 60 + i as u64));
    }
    let hot2 = filter_hot_sessions(plenty_recent, now_unix);
    assert_eq!(hot2.len(), 10);
    assert!(hot2.iter().all(|s| s.id.starts_with("r-")));

    // Case 3: Quiet node with 0 recent (<48h) sessions and 30 old sessions -> keeps exact top 8.
    let quiet: Vec<SessionListItem> = (0..30)
        .rev()
        .map(|i| mk(&format!("q-{i:02}"), 100 + i as u64))
        .collect();
    let hot3 = filter_hot_sessions(quiet, now_unix);
    let hot3_ids: HashSet<String> = hot3.iter().map(|s| s.id.clone()).collect();
    assert_eq!(hot3.len(), 8);
    for i in 0..8 {
        assert!(hot3_ids.contains(&format!("q-{i:02}")));
    }
    assert!(!hot3_ids.contains("q-08"));
}

#[test]
fn resolve_approval_allow_always_persistent_updates_memory_emits_event_and_persists_outside_lock() {
    let tmp = std::env::temp_dir().join(format!("ax-apr-persist-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).unwrap();
    let fake_anix = tmp.join("fake-anix.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&fake_anix, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&fake_anix).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_anix, perms).unwrap();
    }
    let cfg_path = tmp.join("agent-config.json");
    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(fake_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Ask),
    })
    .expect("start engine");

    let created = engine
        .create_session(CreateSessionRequest {
            title: Some("Approval Persist Test".into()),
            cwd: Some(tmp.to_string_lossy().into_owned()),
            policy: Some(ApprovalPolicy::Ask),
            ..Default::default()
        })
        .expect("create session");
    let sid = created.session_id;

    {
        let mut g = engine.lock_inner();
        g.host.agent_config_path = cfg_path.clone();
        g.host.agent_config = workbench_core::config::AgentConfig::default();
        let sess = g.host.session_mut(&sid).unwrap();
        sess.approvals.enqueue_remote(workbench_proto::ApprovalSummary {
            approval_id: "apr-persist-1".into(),
            session_id: sid.clone(),
            worker_id: "main".into(),
            cmd: "mycustomtool --check".into(),
            cwd: tmp.to_string_lossy().into_owned(),
            always_allow_bin: Some("mycustomtool".into()),
            editable: true,
            remote: false,
        });
    }

    let rx = engine.subscribe_events_std();
    engine
        .execute_command(ClientCommand::ResolveApproval {
            session_id: sid.clone(),
            approval_id: "apr-persist-1".into(),
            decision: ApprovalDecision::AllowAlwaysPersistent,
        })
        .expect("resolve persistent approval");

    // 1. ApprovalResolved event was emitted promptly
    let mut saw_resolved = false;
    while let Ok((_, ev)) = rx.try_recv() {
        if matches!(
            ev,
            ServerEvent::ApprovalResolved {
                ref approval_id,
                remaining_count: 0,
                ..
            } if approval_id == "apr-persist-1"
        ) {
            saw_resolved = true;
            break;
        }
    }
    assert!(saw_resolved, "expected ApprovalResolved broadcast");

    // 2. Both in-memory config and on-disk config.json contain `mycustomtool`
    {
        let g = engine.lock_inner();
        assert!(
            g.host
                .agent_config
                .always_allowed_commands
                .iter()
                .any(|c| c == "mycustomtool"),
            "in-memory always_allowed_commands must include mycustomtool"
        );
    }
    let disk_cfg = workbench_core::config::AgentConfig::load_or_init_at(&cfg_path).unwrap();
    assert!(
        disk_cfg
            .always_allowed_commands
            .iter()
            .any(|c| c == "mycustomtool"),
        "persisted config.json must include mycustomtool"
    );

    engine.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn system_dreamer_session_is_hidden_auto_denies_approvals_and_reports_idle_metrics() {
    let tmp = std::env::temp_dir().join(format!(
        "anix-dreamer-host-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let dummy_anix = tmp.join("dummy-anix");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &dummy_anix,
            "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&dummy_anix).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dummy_anix, perms).unwrap();
    }
    #[cfg(windows)]
    {
        std::fs::write(&dummy_anix, "").unwrap();
    }

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(dummy_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Auto),
    })
    .expect("start engine");

    let dream_snap = engine
        .create_session(CreateSessionRequest {
            model: None,
            provider: None,
            effort: Some("low".into()),
            acp_profile: None,
            acp_resume_session: None,
            cwd: Some(tmp.display().to_string()),
            policy: Some(ApprovalPolicy::Plan),
            acp_mode: None,
            title: Some("[dream] chief".into()),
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
            source: Some("system:dreamer".into()),
            muted_in_sidebar: true,
            background: true,
        })
        .expect("create dreamer session");
    let dsid = dream_snap.session_id.clone();

    // 1. system:dreamer sessions must NEVER appear in `list_sessions()`.
    let listed = engine.list_sessions();
    assert!(
        !listed.iter().any(|s| s.id == dsid),
        "system:dreamer session must stay hidden from list_sessions"
    );

    // 2. Any approval request on a system:dreamer session is IMMEDIATELY denied (never queued,
    //    no ApprovalRequested event emitted).
    let ev_rx = engine.subscribe_events_std();
    let mut pending_apr = workbench_core::approve::PendingApproval::detached(
        "main",
        "rm -rf /",
        tmp.display().to_string(),
    );
    pending_apr.session_id = Some(dsid.clone());
    engine.handle_incoming_approval(pending_apr);
    let metrics = engine
        .session_idle_metrics(&dsid)
        .expect("session_idle_metrics");
    assert_eq!(metrics.pending_approvals_count, 0);
    assert_eq!(metrics.pending_elicitations_count, 0);
    assert!(!metrics.busy);
    assert!(!metrics.compacting);

    // 3. Any elicitation request on a system:dreamer session is IMMEDIATELY cancelled (never queued,
    //    no ElicitationRequested event emitted).
    let mut pending_elc = workbench_core::approve::PendingElicitation::detached(
        "main",
        None,
        workbench_proto::ElicitationMode::Form,
        "Ask user?",
        None,
        None,
    );
    pending_elc.session_id = Some(dsid.clone());
    engine.handle_incoming_elicitation(pending_elc);
    let metrics2 = engine.session_idle_metrics(&dsid).unwrap();
    assert_eq!(metrics2.pending_elicitations_count, 0);
    while let Ok((_, ev)) = ev_rx.try_recv() {
        assert!(
            !matches!(
                ev,
                ServerEvent::ApprovalRequested { .. } | ServerEvent::ElicitationRequested { .. }
            ),
            "system:dreamer must never emit ApprovalRequested or ElicitationRequested: {ev:?}"
        );
    }

    engine.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn cold_acp_session_idle_metrics_supports_compact_resolution() {
    let tmp = std::env::temp_dir().join(format!(
        "anix-compact-cap-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let dummy_anix = tmp.join("dummy-anix");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &dummy_anix,
            "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&dummy_anix).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dummy_anix, perms).unwrap();
    }
    #[cfg(windows)]
    {
        std::fs::write(&dummy_anix, "").unwrap();
    }

    let engine = WorkbenchEngine::start(EngineConfig {
        cwd: tmp.clone(),
        anix_bin: Some(dummy_anix),
        acp_bin: None,
        config_file: None,
        base_shell: None,
        sandbox: None,
        mode: Some(ApprovalPolicy::Auto),
    })
    .expect("start engine");

    let sessions_root = engine.sessions_dir();
    let write_cold_meta =
        |sid: &str, acp_profile: Option<&str>, last_supports_compact: Option<bool>| {
            let sdir = sessions_root.join("proj-compact").join(sid);
            std::fs::create_dir_all(&sdir).unwrap();
            let now = workbench_proto::now_rfc3339();
            let meta = workbench_core::session::SessionMeta {
                id: sid.to_owned(),
                title: sid.to_owned(),
                cwd: tmp.clone(),
                created_at: now.clone(),
                updated_at: now,
                agent_path: PathBuf::from("anix"),
                model: Some("gemini-4-neon".into()),
                provider: acp_profile.map(|p| format!("acp:{p}")),
                reasoning_effort: None,
                acp_profile: acp_profile.map(str::to_owned),
                acp_session_id: acp_profile.map(|_| format!("ext-{sid}")),
                acp_mode: None,
                import_source: None,
                external_session_id: None,
                last_context_tokens: Some(250_000),
                last_context_max_tokens: Some(1_000_000),
                last_supports_compact,
                reply_seq: 12,
                completion_seq: 12,
                read_seq: 12,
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
                source: Some("bot:ops".into()),
                muted_in_sidebar: true,
                remote_children: Vec::new(),
                visual_ui_spec_version: 0,
                injected_contexts: std::collections::BTreeMap::new(),
                auto_resume: None,
                prev_session_id: None,
                active_wal: sdir.join("main.wal.jsonl"),
                active_leaf: None,
                approval_policy: ApprovalPolicy::Auto,
            };
            workbench_core::session::save_session_meta(&sdir, &meta).unwrap();
        };

    // 1. Cold `acp:agy` with `last_supports_compact = None` -> true (both cold & after hydrate).
    write_cold_meta("s-cold-agy", Some("agy"), None);
    let m_agy = engine
        .session_idle_metrics("s-cold-agy")
        .expect("cold agy metrics");
    assert!(
        m_agy.supports_compact,
        "cold acp:agy session must report supports_compact == true"
    );
    engine
        .ensure_session_loaded("s-cold-agy")
        .expect("hydrate agy session");
    let m_agy_hydrated = engine
        .session_idle_metrics("s-cold-agy")
        .expect("hydrated agy metrics");
    assert!(
        m_agy_hydrated.supports_compact,
        "hydrated acp:agy session must retain supports_compact == true"
    );

    // 2. Cold non-agy ACP with `last_supports_compact = Some(false)` -> false.
    write_cold_meta("s-cold-codex", Some("codex"), Some(false));
    let m_codex = engine
        .session_idle_metrics("s-cold-codex")
        .expect("cold codex metrics");
    assert!(
        !m_codex.supports_compact,
        "cold non-agy ACP session with last_supports_compact=Some(false) must be false"
    );

    // 3. Cold non-agy ACP with `last_supports_compact = Some(true)` -> true.
    write_cold_meta("s-cold-claude", Some("claude"), Some(true));
    let m_claude = engine
        .session_idle_metrics("s-cold-claude")
        .expect("cold claude metrics");
    assert!(
        m_claude.supports_compact,
        "cold ACP session with last_supports_compact=Some(true) must be true"
    );

    engine.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}
