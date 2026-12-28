//! Rust <-> TypeScript Wire Contract Golden Test.
//!
//! Serializes real `workbench-proto` / `hive-auth` DTOs into
//! `crates/anix-web/web/tests/fixtures/wire-contract.json` and verifies that the committed golden
//! fixture matches bit-for-bit. The companion `bun test` (`web/tests/wireContract.test.ts`)
//! imports the exact same JSON fixture and validates TypeScript types, field names, and frontend
//! projectors (`sidebarTree`, `transcriptProjection`, `format`) against it.
//!
//! Run with `UPDATE_WIRE_CONTRACT=1 cargo test -p anix-web --test wire_contract` after intentional
//! breaking wire changes, then update the TypeScript definitions & `wireContract.test.ts`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anix_proto::provider::TokenUsage;
use hive_auth::web_auth::{WebSessionRecord, WebSessionView};
use serde_json::{Value, json};
use workbench_core::session::normalize_cwd_str;
use workbench_proto::{
    ActiveToolSnapshot, ApprovalPolicy, BackendCapabilities, CustomSlashCommandDto, HostInfo,
    ModelOptionInfo, PlanStep, PlanStepStatus, QueuedPromptSnapshot, ServerEvent, SessionListItem,
    SessionSnapshot, TimelineItem, TimelineItemKind, TimelineSnapshot, ToolCallDetail,
    ToolCallMeta, ToolCategory, ToolChipTone, ToolParamChip, WorkerSnapshot,
};

fn build_canonical_wire_fixture() -> Value {
    let mut acp_models = BTreeMap::new();
    acp_models.insert(
        "dsh".to_owned(),
        vec![ModelOptionInfo {
            id: "deepseek-flash".to_owned(),
            label: "DeepSeek Flash".to_owned(),
            group: Some("DeepSeek Account".to_owned()),
        }],
    );

    let host_info = HostInfo {
        version: "0.0.18".to_owned(),
        cwd: "/Users/demo/project".to_owned(),
        hostname: "dev-box".to_owned(),
        git_branch: Some("main".to_owned()),
        git_dirty: false,
        acp_available: true,
        acp_profiles: Vec::new(),
        open_sessions: vec!["s-root-01".to_owned()],
        active_session_id: "s-root-01".to_owned(),
        known_models: vec!["openai/gpt-5".to_owned()],
        recent_models: vec!["openai/gpt-5".to_owned()],
        model_efforts: BTreeMap::from([("openai/gpt-5".to_owned(), "high".to_owned())]),
        configured_providers: vec!["openai".to_owned()],
        acp_models,
        custom_commands: vec![CustomSlashCommandDto {
            name: "/review".to_owned(),
            description: "Review git diff".to_owned(),
            source: "skill".to_owned(),
        }],
        default_pinned_nav: None,
    };

    let sessions = vec![
        SessionListItem {
            id: "s-root-01".to_owned(),
            title: "Build Harness".to_owned(),
            cwd: normalize_cwd_str("/Users/demo/project/"),
            is_current_project: true,
            created_at: "2026-12-15T00:00:00Z".to_owned(),
            updated_at: "2026-12-15T01:00:00Z".to_owned(),
            model: Some("gpt-5".to_owned()),
            provider: Some("openai".to_owned()),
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
            is_open: true,
            is_busy: false,
            has_pending_approval: false,
            has_pending_elicitation: false,
            has_unread: false,
            last_preview: Some("All harness tests passed.".to_owned()),
            draft_preview: Some("Draft follow-up".to_owned()),
            active_activity: None,
        },
        SessionListItem {
            id: "s-child-01".to_owned(),
            title: "[acp:dsh] Audit routes".to_owned(),
            cwd: normalize_cwd_str("/Users/demo/project/"),
            is_current_project: true,
            created_at: "2026-12-15T00:10:00Z".to_owned(),
            updated_at: "2026-12-15T00:50:00Z".to_owned(),
            model: Some("deepseek-flash".to_owned()),
            provider: Some("acp:dsh".to_owned()),
            acp_profile: Some("dsh".to_owned()),
            acp_session_id: Some("dsh-ext-1".to_owned()),
            import_source: None,
            parent_session_id: Some("s-root-01".to_owned()),
            parent_node: Some("dev-box".to_owned()),
            delegated_by: Some("s-root-01".to_owned()),
            workspace_mode: Some("worktree".to_owned()),
            policy: Some(ApprovalPolicy::Plan),
            acp_mode: Some("plan".to_owned()),
            worktree_branch: Some("anix/sub-01".to_owned()),
            worktree_repo_root: Some("/Users/demo/project".to_owned()),
            workflow_run_id: None,
            workflow_step_key: None,
            source: None,
            muted_in_sidebar: false,
            turn_count: 1,
            is_open: false,
            is_busy: false,
            has_pending_approval: false,
            has_pending_elicitation: false,
            has_unread: true,
            last_preview: Some("Checked 79 routes.".to_owned()),
            draft_preview: None,
            active_activity: None,
        },
    ];

    let plan_steps = vec![
        PlanStep {
            title: "Write auth matrix test".to_owned(),
            status: PlanStepStatus::Done,
        },
        PlanStep {
            title: "Verify wire contract".to_owned(),
            status: PlanStepStatus::InProgress,
        },
    ];

    let timeline_items = vec![
        TimelineItem {
            seq: 1,
            id: "item-1".to_owned(),
            ts: "2026-12-15T00:00:01Z".to_owned(),
            kind: TimelineItemKind::UserMessage {
                worker_id: "main".to_owned(),
                text: "Run harness checks".to_owned(),
                origin: Some(workbench_proto::PromptOrigin::Human),
                steering: false,
                media: Vec::new(),
                sender: None,
            },
        },
        TimelineItem {
            seq: 2,
            id: "item-2".to_owned(),
            ts: "2026-12-15T00:00:02Z".to_owned(),
            kind: TimelineItemKind::ToolCall {
                tool_call_id: "tc-1".to_owned(),
                worker_id: "main".to_owned(),
                name: "run_command".to_owned(),
                cmd: "cargo test".to_owned(),
                input: Some(r#"{"command":"cargo test"}"#.to_owned()),
                output: Some("test result: ok".to_owned()),
                exit_code: Some(0),
                turn_id: Some(1),
                duration_ms: Some(420),
                running: false,
                waiting: false,
                omitted_bytes: None,
                meta: Some(Box::new(ToolCallMeta {
                    category: ToolCategory::Commands,
                    summary: Some("Run unit tests".to_owned()),
                    detail: Some(ToolCallDetail::Shell {
                        command: "cargo test".to_owned(),
                        command_first_line: "cargo test".to_owned(),
                        cwd: Some("/Users/demo/project".to_owned()),
                        unsandboxed: false,
                        background_label: None,
                        chips: vec![ToolParamChip {
                            key: "cwd".to_owned(),
                            label: "project".to_owned(),
                            title: Some("/Users/demo/project".to_owned()),
                            tone: ToolChipTone::Default,
                        }],
                    }),
                })),
            },
        },
        TimelineItem {
            seq: 3,
            id: "item-3".to_owned(),
            ts: "2026-12-15T00:00:03Z".to_owned(),
            kind: TimelineItemKind::AssistantMessage {
                worker_id: "main".to_owned(),
                text: "All harness tests passed.".to_owned(),
                streaming: false,
                model: Some("gpt-5".to_owned()),
                provider: Some("openai".to_owned()),
                input_tokens: Some(1200),
                output_tokens: Some(80),
            },
        },
    ];

    let snapshot = SessionSnapshot {
        session_id: "s-root-01".to_owned(),
        title: "Build Harness".to_owned(),
        cwd: PathBuf::from("/Users/demo/project"),
        persisted: true,
        focused_worker: "main".to_owned(),
        policy: ApprovalPolicy::Ask,
        acp_mode: None,
        capabilities: BackendCapabilities::for_native(Some("high".to_owned())),
        acp_replay_pending: false,
        draft_model: "gpt-5".to_owned(),
        draft_provider: "openai".to_owned(),
        draft_effort: Some("high".to_owned()),
        draft_text: "Draft follow-up".to_owned(),
        draft_rev: 1,
        import_source: None,
        parent_session_id: None,
        parent_node: None,
        delegated_by: None,
        workspace_mode: None,
        worktree_branch: None,
        workflow_run_id: None,
        workflow_step_key: None,
        source: None,
        muted_in_sidebar: false,
        workers: vec![WorkerSnapshot {
            worker_id: "main".to_owned(),
            alive: true,
            busy: false,
            compacting: false,
            receiving_reasoning: false,
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            model_label: Some("GPT-5".to_owned()),
            current_leaf: Some(3),
            session_usage: TokenUsage {
                input_tokens: 1200,
                output_tokens: 80,
                cached_tokens: Some(0),
                cache_write_tokens: Some(0),
                reasoning_tokens: None,
                cost: None,
            },
            session_cost_usd: Some(0.01),
            context: None,
            total_turns: 2,
            total_tools: 1,
            last_exit_code: Some(0),
            live_tps: None,
            last_ttft_ms: Some(150),
            active_tools: vec![ActiveToolSnapshot {
                id: "tc-1".to_owned(),
                name: "run_command".to_owned(),
                cmd: "cargo test".to_owned(),
                elapsed_ms: 420,
                category: ToolCategory::Commands,
                backgrounded: false,
                cancellable: false,
                terminal_id: None,
            }],
            background_tasks: Vec::new(),
            plan_steps,
            queued_prompts: vec![QueuedPromptSnapshot {
                id: "q-1".to_owned(),
                text: "Next follow-up".to_owned(),
                origin: workbench_proto::PromptOrigin::Human,
            }],
            active_holds_count: 0,
            active_subagents_count: 0,
            active_subagents: Vec::new(),
        }],
        pending_approvals: Vec::new(),
        pending_elicitations: Vec::new(),
        timeline: TimelineSnapshot {
            seq: 3,
            total_items: timeline_items.len(),
            truncated: false,
            view: workbench_proto::TimelineView::Full,
            items: timeline_items,
        },
    };

    let events = vec![
        ServerEvent::HostChanged,
        ServerEvent::SessionsChanged,
        ServerEvent::DraftUpdated {
            session_id: "s-root-01".to_owned(),
            text: "Draft follow-up".to_owned(),
            rev: 1,
            source_client_id: None,
        },
    ];

    let web_session_rec: WebSessionRecord = serde_json::from_value(json!({
        "session_id": "ws-01",
        "label": "MacBook Chrome",
        "created_at": 1_797_000_000u64,
        "expires_at": 1_799_592_000u64,
        "last_used_at": 1_797_100_000u64,
        "user_agent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36",
        "secret_hash": "deadbeef"
    }))
    .expect("deserialize WebSessionRecord");
    let web_session = WebSessionView::from(&web_session_rec);
    let web_session_json = serde_json::to_value(&web_session).expect("serialize WebSessionView");
    assert!(
        web_session_json.get("secret_hash").is_none(),
        "WebSessionView must never serialize secret_hash over the wire"
    );

    let path_normalization_cases: Vec<Value> = [
        ("/Users/demo/project/", "/Users/demo/project"),
        ("/Users/demo/project///", "/Users/demo/project"),
        ("/", "/"),
        (r"C:\Users\demo\project\", r"C:\Users\demo\project"),
        (r"C:\", r"C:\"),
        (r"D:/work/anix/", r"D:/work/anix"),
    ]
    .into_iter()
    .map(|(raw, expected)| {
        let actual = normalize_cwd_str(raw);
        assert_eq!(
            actual, expected,
            "Rust normalize_cwd_str mismatch for {raw}"
        );
        json!({ "raw": raw, "normalized": actual })
    })
    .collect();

    json!({
        "host": host_info,
        "sessions": sessions,
        "snapshot": snapshot,
        "events": events,
        "web_session": web_session,
        "path_normalization_cases": path_normalization_cases,
    })
}

#[test]
fn rust_wire_contract_matches_ts_golden_fixture() {
    let fixture_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/tests/fixtures/wire-contract.json");
    let current = build_canonical_wire_fixture();
    let formatted = format!("{}\n", serde_json::to_string_pretty(&current).unwrap());

    if std::env::var("UPDATE_WIRE_CONTRACT").as_deref() == Ok("1") || !fixture_path.exists() {
        if let Some(parent) = fixture_path.parent() {
            fs::create_dir_all(parent).expect("create fixtures dir");
        }
        fs::write(&fixture_path, &formatted).expect("write wire-contract.json");
    }

    let disk_raw = fs::read_to_string(&fixture_path).expect("read wire-contract.json");
    let disk_val: Value = serde_json::from_str(&disk_raw).expect("parse wire-contract.json");
    assert_eq!(
        disk_val, current,
        "Wire DTOs drifted from web/tests/fixtures/wire-contract.json!\n\
         Run `UPDATE_WIRE_CONTRACT=1 cargo test -p anix-web --test wire_contract` and update TypeScript DTOs."
    );
}

#[test]
fn send_prompt_wire_contract_supports_optional_client_message_id() {
    let cmd_json = json!({
        "type": "send_prompt",
        "session_id": "s-root-01",
        "text": "hello via hot ws",
        "delivery": "steer",
        "client_message_id": "cm_0123456789abcdef"
    });
    let cmd: workbench_proto::ClientCommand =
        serde_json::from_value(cmd_json).expect("deserialize SendPrompt with client_message_id");
    let re = serde_json::to_value(&cmd).expect("serialize SendPrompt");
    assert_eq!(re["type"], "send_prompt");
    assert_eq!(re["client_message_id"], "cm_0123456789abcdef");

    let legacy_cmd: workbench_proto::ClientCommand = serde_json::from_value(json!({
        "type": "send_prompt",
        "session_id": "s-root-01",
        "text": "legacy client"
    }))
    .expect("deserialize legacy SendPrompt without client_message_id");
    let re_legacy = serde_json::to_value(&legacy_cmd).expect("serialize legacy SendPrompt");
    assert!(re_legacy.get("client_message_id").is_none());
}
