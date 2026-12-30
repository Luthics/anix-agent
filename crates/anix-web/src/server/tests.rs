use super::*;

#[cfg(test)]
mod light_node_tests {
    use super::*;

    #[test]
    fn fallback_describe_filters_internal_caps_and_reads_labels() {
        let mut labels = BTreeMap::new();
        labels.insert("os".into(), "espidf".into());
        labels.insert("arch".into(), "xtensa".into());
        labels.insert("chip".into(), "esp32s3-n16r8".into());
        labels.insert("runtime".into(), "anix-esp32-hive".into());

        let topo = anix_hive::TopologySnapshot {
            ok: true,
            node_id: "mac".into(),
            listen: Some("127.0.0.1:19001".into()),
            advertise: "127.0.0.1:19001".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            uptime_ms: 1000,
            inflight: 0,
            dlq_count: 0,
            workbench_available: true,
            relay_url: None,
            relay_connected: true,
            relays: Vec::new(),
            capabilities: vec!["spawn.agent".into()],
            labels: BTreeMap::new(),
            taints: Vec::new(),
            seeds: Vec::new(),
            peers: vec![anix_hive::TopologyPeerView {
                id: "esp32-s3".into(),
                endpoint: "anixr://esp32-s3".into(),
                scheme: "anixr".into(),
                capabilities: vec![
                    "esp32s3".into(),
                    "rgb_led".into(),
                    "gpio".into(),
                    "device_info".into(),
                    "ping.esp32-s3".into(),
                    "describe.esp32-s3".into(),
                    "tool.esp32-s3".into(),
                ],
                labels,
                taints: Vec::new(),
                is_relay: true,
                dynamic: true,
                enabled: true,
                cost_tier: 2,
                max_concurrency: 4,
                inflight: 0,
                ewma_latency_ms: 110.0,
                successes: 3,
                failures: 0,
                pheromones: BTreeMap::new(),
            }],
            recent_events: Vec::new(),
        };

        let (schema, has_describe, has_tool) = build_fallback_node_describe("esp32-s3", &topo);
        assert!(has_describe);
        assert!(has_tool);
        assert_eq!(schema.node_id, "esp32-s3");
        assert_eq!(schema.os, "espidf");
        assert_eq!(schema.arch, "xtensa");
        assert_eq!(schema.runtime, "anix-esp32-hive");
        assert_eq!(schema.supports_tool_direct, Some(true));
        assert_eq!(
            schema.capabilities,
            vec!["esp32s3", "rgb_led", "gpio", "device_info"]
        );
    }

    #[test]
    fn describe_preserves_flat_and_android_safety_metadata() {
        let meta = serde_json::json!({
            "sensitivity": "medium", "side_effect": false, "requires_presence": true,
            "auto_query": false, "background_allowed": false, "approval": "prompt_owner", "backend":"framework"
        });
        for nested in [false, true] {
            let mut raw = if nested {
                serde_json::json!({"safety": meta})
            } else {
                meta.clone()
            };
            raw["name"] = "clipboard_read".into();
            let action: NodeCapabilityAction = serde_json::from_value(raw).unwrap();
            let mut result = serde_json::to_value(action).unwrap();
            let obj = result.as_object_mut().unwrap();
            for field in ["name", "kind", "description", "parameters"] {
                obj.remove(field);
            }
            assert_eq!(if nested { &result["safety"] } else { &result }, &meta);
        }
        let legacy: NodeCapabilityAction = serde_json::from_str(r#"{"name":"rgb_led"}"#).unwrap();
        assert_eq!(
            serde_json::to_value(legacy).unwrap(),
            serde_json::json!({
                "name": "rgb_led", "kind": "action", "description": "", "parameters": null
            })
        );
    }

    #[test]
    fn merge_describe_hydrates_missing_metadata_from_topology() {
        let raw = r#"{
            "schema_version": 1,
            "node_id": "esp32-s3",
            "kind": "iot",
            "supports_chat": true,
            "actions": [
                {
                    "name": "rgb_led",
                    "kind": "action",
                    "description": "Set onboard RGB LED",
                    "parameters": {"type": "object", "properties": {"r": {"type": "integer"}}},
                    "ui": {"widget": "rgb_sliders"}
                }
            ]
        }"#;
        let parsed: NodeDescribeSchema = serde_json::from_str(raw).unwrap();
        let mut labels = BTreeMap::new();
        labels.insert("chip".into(), "esp32s3-n16r8".into());
        let fallback = NodeDescribeSchema {
            schema_version: 1,
            node_id: "esp32-s3".into(),
            kind: "iot".into(),
            runtime: "anix-esp32-hive".into(),
            os: "espidf".into(),
            arch: "xtensa".into(),
            supports_chat: true,
            supports_tool_direct: Some(true),
            supports_history: None,
            supports_set_model: None,
            model: None,
            dialect: None,
            models: Vec::new(),
            labels,
            capabilities: vec!["rgb_led".into()],
            actions: Vec::new(),
        };

        let merged = merge_describe_with_topology(parsed, "esp32-s3", &fallback, true);
        assert_eq!(merged.runtime, "anix-esp32-hive");
        assert_eq!(merged.os, "espidf");
        assert_eq!(
            merged.labels.get("chip").map(String::as_str),
            Some("esp32s3-n16r8")
        );
        assert_eq!(merged.supports_tool_direct, Some(true));
        assert_eq!(merged.actions.len(), 1);
        assert_eq!(
            merged.actions[0]
                .ui
                .as_ref()
                .and_then(|u| u.widget.as_deref()),
            Some("rgb_sliders")
        );
    }

    #[test]
    fn resolve_delegated_policy_defaults_to_plan_without_workspace_coupling() {
        use workbench_proto::ApprovalPolicy;

        // Explicit policy always wins; omitted policy always defaults to Plan (never silently inherited).
        assert_eq!(
            resolve_delegated_policy(Some(ApprovalPolicy::Auto)),
            ApprovalPolicy::Auto
        );
        assert_eq!(
            resolve_delegated_policy(Some(ApprovalPolicy::Ask)),
            ApprovalPolicy::Ask
        );
        assert_eq!(
            resolve_delegated_policy(Some(ApprovalPolicy::Plan)),
            ApprovalPolicy::Plan
        );
        assert_eq!(resolve_delegated_policy(None), ApprovalPolicy::Plan);

        // Remote writable delegation (`ask`/`auto` over Hive mesh) MUST specify explicit `cwd`.
        assert!(validate_remote_write_cwd(false, ApprovalPolicy::Auto, None).is_ok());
        assert!(validate_remote_write_cwd(true, ApprovalPolicy::Plan, None).is_ok());
        assert!(validate_remote_write_cwd(true, ApprovalPolicy::Ask, None).is_err());
        assert!(validate_remote_write_cwd(true, ApprovalPolicy::Auto, None).is_err());
        assert!(
            validate_remote_write_cwd(
                true,
                ApprovalPolicy::Auto,
                Some(std::path::Path::new("/srv/app"))
            )
            .is_ok()
        );

        // Parser checks (native rejects arbitrary mode IDs and legacy `readonly`/`ro`; ACP accepts backend-native mode IDs).
        assert_eq!(parse_delegated_policy(None, true).unwrap(), (None, None));
        assert_eq!(
            parse_delegated_policy(Some("  "), true).unwrap(),
            (None, None)
        );
        assert_eq!(
            parse_delegated_policy(Some("AUTO"), true).unwrap(),
            (Some(ApprovalPolicy::Auto), None)
        );
        assert_eq!(
            parse_delegated_policy(Some("ask"), true).unwrap(),
            (Some(ApprovalPolicy::Ask), None)
        );
        assert_eq!(
            parse_delegated_policy(Some("plan"), true).unwrap(),
            (Some(ApprovalPolicy::Plan), None)
        );
        assert!(parse_delegated_policy(Some("readonly"), true).is_err());
        assert!(parse_delegated_policy(Some("readonly"), false).is_err());
        assert!(parse_delegated_policy(Some("ro"), false).is_err());
        assert!(parse_delegated_policy(Some("agent-full-access"), true).is_err());
        assert_eq!(
            parse_delegated_policy(Some("agent-full-access"), false).unwrap(),
            (Some(ApprovalPolicy::Auto), Some("agent-full-access".into()))
        );
        assert_eq!(
            parse_delegated_policy(Some("workspace-write"), false).unwrap(),
            (Some(ApprovalPolicy::Ask), Some("workspace-write".into()))
        );
        assert_eq!(
            parse_delegated_policy(Some("read-only"), false).unwrap(),
            (Some(ApprovalPolicy::Plan), Some("read-only".into()))
        );
        assert!(parse_delegated_policy(Some("bad mode; rm -rf /"), false).is_err());
    }

    #[test]
    fn gzip_and_ws_compression_roundtrip_and_thresholds() {
        use std::io::Read as _;

        // Small payloads remain uncompressed text frames.
        let small = r#"{"type":"timeline_patches","patches":[]}"#.to_owned();
        assert!(matches!(
            encode_ws_outgoing(small.clone(), true),
            Message::Text(_)
        ));
        // Large JSON payloads compress into gzip binary frames when `compress == true`.
        let large = format!(
            "{{\"type\":\"snapshot\",\"items\":[{}]}}",
            (0..200)
                .map(|i| format!(
                    "{{\"id\":\"t-{i}\",\"kind\":\"tool_call\",\"cmd\":\"cargo test\"}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(large.len() > WS_GZIP_MIN_BYTES);
        assert!(matches!(
            encode_ws_outgoing(large.clone(), false),
            Message::Text(_)
        ));
        match encode_ws_outgoing(large.clone(), true) {
            Message::Binary(bytes) => {
                assert!(bytes.len() < large.len() / 2);
                assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
                let mut dec = flate2::read::GzDecoder::new(bytes.as_ref());
                let mut out = String::new();
                dec.read_to_string(&mut out).expect("gunzip ws payload");
                assert_eq!(out, large);
            }
            other => panic!("expected gzip Binary frame, got {other:?}"),
        }

        // SSE and binary images must never be gzipped; JSON/JS/CSS/HTML should.
        assert!(!is_compressible_content_type("text/event-stream"));
        assert!(!is_compressible_content_type("image/png"));
        assert!(is_compressible_content_type(
            "application/json; charset=utf-8"
        ));
        assert!(is_compressible_content_type("application/javascript"));
        assert!(is_compressible_content_type("text/css"));
    }

    #[tokio::test]
    async fn precompressed_web_assets_negotiate_gzip_and_plain_cleanly() {
        let mut gz_hdrs = HeaderMap::new();
        gz_hdrs.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip, deflate"),
        );
        assert!(request_accepts_gzip(&gz_hdrs));

        let mut no_gz_hdrs = HeaderMap::new();
        no_gz_hdrs.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0, identity"),
        );
        assert!(!request_accepts_gzip(&no_gz_hdrs));

        let build_id = embedded_ui_build_id();
        assert_ne!(build_id, "dev", "web/dist/index.html must be embedded");
        assert!(
            build_id.starts_with("index-") && build_id.ends_with(".js"),
            "unexpected build id: {build_id}"
        );

        // Serving an embedded JS bundle to a gzip-capable browser returns precompressed bytes.
        let resp_gz = serve_ui_asset(None, build_id, &gz_hdrs);
        assert_eq!(resp_gz.status(), StatusCode::OK);
        assert_eq!(
            resp_gz.headers().get(header::CONTENT_ENCODING),
            Some(&HeaderValue::from_static("gzip"))
        );
        assert_eq!(
            resp_gz.headers().get(header::VARY),
            Some(&HeaderValue::from_static("Accept-Encoding"))
        );
        let gz_bytes = axum::body::to_bytes(resp_gz.into_body(), 16 * 1024 * 1024)
            .await
            .expect("read gzip asset");
        assert_eq!(&gz_bytes[..2], &[0x1f, 0x8b]);

        // Serving the same asset to a non-gzip client transparently gunzips to exact raw bytes.
        let resp_plain = serve_ui_asset(None, build_id, &no_gz_hdrs);
        assert_eq!(resp_plain.status(), StatusCode::OK);
        assert!(resp_plain.headers().get(header::CONTENT_ENCODING).is_none());
        let plain_bytes = axum::body::to_bytes(resp_plain.into_body(), 16 * 1024 * 1024)
            .await
            .expect("read plain asset");
        assert!(plain_bytes.len() > gz_bytes.len() * 2);
        assert_eq!(
            gunzip_bytes(&gz_bytes).as_deref(),
            Some(plain_bytes.as_ref())
        );
    }

    #[test]
    fn query_bool_flags_accept_numeric_and_standard_values() {
        let q1: Query<ReadFileQuery> = Query::try_from_uri(
            &"/api/file?path=%2Ftmp%2Fa.png&raw=1"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("raw=1 must parse");
        assert_eq!(q1.0.path, "/tmp/a.png");
        assert_eq!(q1.0.raw, Some(true));
        assert_eq!(q1.0.download, None);

        let q2: Query<ReadFileQuery> = Query::try_from_uri(
            &"/api/file?path=%2Ftmp%2Fa.png&raw=true&download=0"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("raw=true&download=0 must parse");
        assert_eq!(q2.0.raw, Some(true));
        assert_eq!(q2.0.download, Some(false));

        let q3: Query<ReadFileQuery> = Query::try_from_uri(
            &"/api/file?path=%2Ftmp%2Fa.png&download=1"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("download=1 must parse");
        assert_eq!(q3.0.download, Some(true));

        let q6: Query<NodeDescribeQuery> = Query::try_from_uri(
            &"/api/hive/nodes/n1/describe?force=1"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("force=1 must parse");
        assert_eq!(q6.0.force, Some(true));

        let q7: Query<NotificationsQuery> =
            Query::try_from_uri(&"/api/hive/notifications?unread=1".parse::<Uri>().unwrap())
                .expect("unread=1 must parse");
        assert_eq!(q7.0.unread, Some(true));

        let q8: Query<UsageStatsQuery> = Query::try_from_uri(
            &"/api/usage/stats?include_external=0"
                .parse::<Uri>()
                .unwrap(),
        )
        .expect("include_external=0 must parse");
        assert_eq!(q8.0.include_external, Some(false));
    }

    #[test]
    fn resolve_delegated_parent_never_chains_sibling_subagents_and_matches_ancestor_cwd() {
        let mk =
            |id: &str, cwd: &str, busy: bool, parent: Option<&str>, delegated_by: Option<&str>| {
                workbench_proto::SessionListItem {
                    id: id.to_owned(),
                    title: id.to_owned(),
                    cwd: cwd.to_owned(),
                    is_current_project: false,
                    created_at: "2026-12-13T00:00:00Z".to_owned(),
                    updated_at: "2026-12-13T00:00:00Z".to_owned(),
                    model: None,
                    provider: None,
                    acp_profile: Some("codex".to_owned()),
                    acp_session_id: None,
                    import_source: None,
                    parent_session_id: parent.map(str::to_owned),
                    parent_node: None,
                    delegated_by: delegated_by.map(str::to_owned),
                    workspace_mode: None,
                    policy: None,
                    acp_mode: None,
                    worktree_branch: None,
                    worktree_repo_root: None,
                    workflow_run_id: None,
                    workflow_step_key: None,
                    source: None,
                    muted_in_sidebar: false,
                    turn_count: 1,
                    is_open: true,
                    is_busy: busy,
                    has_pending_approval: false,
                    has_pending_elicitation: false,
                    has_unread: false,
                    last_preview: None,
                    draft_preview: None,
                    active_activity: None,
                }
            };

        // Sibling readonly subagent W1 is newest and busy in the same cwd,
        // while root session ai-dj-neon is actively running `anix.delegate`: W2 must attach to ai-dj-neon, NOT W1!
        let mut w1 = mk(
            "s-w1",
            "/proj/ai-dj",
            true,
            Some("s-root"),
            Some("mcp:anix"),
        );
        w1.active_activity = Some("Running anix.delegate: child".into());
        let mut root = mk("s-root", "/proj/ai-dj", true, None, None);
        root.active_activity = Some("Running anix.delegate: worker 2".into());
        let sessions = vec![w1, root, mk("s-other", "/proj/spark", true, None, None)];
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/proj/ai-dj")),
                &sessions
            )
            .as_deref(),
            Some("s-root")
        );

        // Explicit child parent normalizes all the way up to the top-level root (flattens staircase).
        let chain = vec![
            mk("s-w2", "/proj/ai-dj", false, Some("s-w1"), Some("mcp:anix")),
            mk(
                "s-w1",
                "/proj/ai-dj",
                false,
                Some("s-root"),
                Some("mcp:anix"),
            ),
            mk("s-root", "/proj/ai-dj", false, None, None),
        ];
        assert_eq!(
            resolve_delegated_parent_session_id(Some("s-w2"), None, &chain).as_deref(),
            Some("s-root")
        );

        // Ancestor cwd disambiguation when two root sessions are both actively delegating:
        // orchestrator in `/works/anix` delegates into `/works/anix/anix-tui` while `/works/spark`
        // also calls `anix.delegate` concurrently.
        let mut orch = mk("s-orch", "/works/anix", true, None, None);
        orch.active_activity = Some("Running anix.delegate: fix tui".into());
        let mut spark = mk("s-spark", "/works/spark", true, None, None);
        spark.active_activity = Some("Running anix.delegate: review spark".into());
        let ancestor_cases = vec![
            mk(
                "s-a22",
                "/works/anix/anix-tui",
                true,
                None,
                Some("mcp:anix"),
            ),
            orch,
            spark,
        ];
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/works/anix/anix-tui")),
                &ancestor_cases
            )
            .as_deref(),
            Some("s-orch")
        );

        // External MCP caller (e.g. Antigravity IDE outside Workbench) delegating into
        // `/Users/wenl/works/xjtu-demo-1` MUST NOT hijack an unrelated busy chat in `/Users/wenl`
        // (`s-c376fa4505` running `kubectl`, NOT `anix.delegate`)!
        let mut unrelated_home = mk("s-c376fa4505", "/Users/wenl", true, None, None);
        unrelated_home.active_activity = Some("Running run_command: kubectl get pods".into());
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/Users/wenl/works/xjtu-demo-1")),
                &[unrelated_home],
            ),
            None
        );

        // If only delegated sessions are busy (e.g. external IDE delegated), do NOT attach to a delegated sibling.
        let external_only = vec![mk(
            "s-a22",
            "/works/anix/anix-tui",
            true,
            None,
            Some("mcp:anix"),
        )];
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/works/anix/anix-tui")),
                &external_only
            ),
            None
        );

        // Ambiguous same-cwd busy roots (e.g. H100 + zhihu both busy in `/Users/wenl`) without
        // active `anix.delegate` disambiguation MUST fail-closed (`None`) instead of hijacking!
        let mut h100 = mk("s-95af8bd4fa", "/Users/wenl", true, None, None);
        h100.active_activity = Some("Running run_command: grep delegate src/".into());
        let mut zhihu = mk("s-7c327a1e28", "/Users/wenl", true, None, None);
        zhihu.active_activity = Some("Thinking…".into());
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/Users/wenl")),
                &[h100.clone(), zhihu.clone()],
            ),
            None
        );
        // Same ambiguity when delegating into a subdirectory `/Users/wenl/Downloads`.
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/Users/wenl/Downloads")),
                &[h100.clone(), zhihu.clone()],
            ),
            None
        );

        // Once `s-7c327a1e28` is actively running `anix.delegate`, disambiguation uniquely picks it
        // even though `s-95af8bd4fa` is also busy in `/Users/wenl`!
        zhihu.active_activity = Some("Running anix.delegate: Red-Team review".into());
        assert_eq!(
            resolve_delegated_parent_session_id(
                None,
                Some(std::path::Path::new("/Users/wenl")),
                &[h100.clone(), zhihu.clone()],
            )
            .as_deref(),
            Some("s-7c327a1e28")
        );
        // Works even when `explicit_cwd` is `None` (cross-node delegate from `mcp.rs`).
        assert_eq!(
            resolve_delegated_parent_session_id(None, None, &[h100.clone(), zhihu.clone()])
                .as_deref(),
            Some("s-7c327a1e28")
        );

        // Remote mesh caller (e.g. older v0.0.17 `luthics-yii` omitting `parent_node` and
        // `parent_session_id`) MUST NEVER hijack a busy local session on `luthicszhao-mb3`!
        let (pnode, psid) = resolve_delegate_parent_binding(
            true,
            "luthics-yii",
            None,
            None,
            Some(std::path::Path::new("/Users/wenl")),
            Some("luthicszhao-mb3"),
            &[h100.clone()],
        );
        assert_eq!(pnode, None);
        assert_eq!(psid, None);

        // Remote mesh caller passing `parent_session_id` without `parent_node` binds back to the
        // verified remote caller node rather than treating it as a local session ID.
        let (pnode2, psid2) = resolve_delegate_parent_binding(
            true,
            "luthics-yii",
            None,
            Some("s-54bfbd18d4"),
            Some(std::path::Path::new("/Users/wenl")),
            Some("luthicszhao-mb3"),
            &[h100],
        );
        assert_eq!(pnode2.as_deref(), Some("luthics-yii"));
        assert_eq!(psid2.as_deref(), Some("s-54bfbd18d4"));
    }

    #[test]
    fn delegated_parent_wakeup_helpers_approval_parsing_and_waiter_guard() {
        let req_allow = ApproveSessionApiRequest {
            approval_id: "apr-1".into(),
            action: "allow_always_session".into(),
            reason: None,
            cmd: None,
        };
        assert_eq!(
            parse_approval_decision(&req_allow).unwrap(),
            workbench_proto::ApprovalDecision::AllowAlwaysSession
        );

        let req_deny = ApproveSessionApiRequest {
            approval_id: "apr-2".into(),
            action: "deny".into(),
            reason: Some("do not touch Disk 0".into()),
            cmd: None,
        };
        assert_eq!(
            parse_approval_decision(&req_deny).unwrap(),
            workbench_proto::ApprovalDecision::Deny {
                reason: Some("do not touch Disk 0".into()),
            }
        );

        let req_bad_edit = ApproveSessionApiRequest {
            approval_id: "apr-3".into(),
            action: "edit".into(),
            reason: None,
            cmd: None,
        };
        assert!(parse_approval_decision(&req_bad_edit).is_err());

        let prompt = build_delegated_prompt(
            "Build VM",
            "direct",
            workbench_proto::ApprovalPolicy::Auto,
            std::path::Path::new("/tmp/vms"),
            Some("s-parent"),
            Some("luthicszhao-mb3"),
            Some("g_vm1"),
            &[],
        );
        assert!(prompt.contains("parent_session: luthicszhao-mb3:s-parent"));
        assert!(prompt.contains("goal_id: g_vm1"));
        assert!(prompt.contains("workspace_mode: direct"));
        assert!(prompt.contains("permission_policy: auto"));
        assert!(prompt.contains("Running directly in target directory"));
        assert!(prompt.contains("orchestrator agent, not a human user"));

        let apr = workbench_proto::ApprovalSummary {
            approval_id: "apr-42".into(),
            session_id: "s-child".into(),
            worker_id: "main".into(),
            cmd: "rm -rf /tmp/foo".into(),
            cwd: "/tmp".into(),
            always_allow_bin: None,
            editable: true,
            remote: false,
        };
        let apr_msg =
            format_parent_approval_wakeup("luthics-yii:s-child", "Phase 1", Some("g_vm1"), &apr);
        assert!(apr_msg.contains("goal_id: g_vm1"));
        assert!(apr_msg.contains("approval_id: apr-42"));
        assert!(apr_msg.contains("approve(id=\"luthics-yii:s-child\", approval_id=\"apr-42\""));

        let done_msg = format_parent_completion_wakeup(
            "luthics-yii:s-child",
            &serde_json::json!({
                "title": "Phase 1",
                "status": "done",
                "turns": 3,
                "summary": "Can I write VM files under D:\\VMs?",
            }),
        );
        assert!(done_msg.contains("child_id: luthics-yii:s-child"));
        assert!(done_msg.contains("Can I write VM files under D:\\VMs?"));
        assert!(done_msg.contains("send(id=\"luthics-yii:s-child\""));

        let waiters: Arc<StdMutex<HashMap<String, usize>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        assert!(!has_active_waiter(&waiters, "s-child"));
        {
            let _g1 = WaiterGuard::enter(&waiters, "s-child");
            assert!(has_active_waiter(&waiters, "s-child"));
            {
                let _g2 = WaiterGuard::enter(&waiters, "s-child");
                assert!(has_active_waiter(&waiters, "s-child"));
            }
            assert!(has_active_waiter(&waiters, "s-child"));
        }
        assert!(!has_active_waiter(&waiters, "s-child"));
    }

    #[test]
    fn send_delivery_report_distinguishes_immediate_steer_and_queued_behind_busy_turn() {
        use workbench_proto::PromptDelivery;

        // Idle target -> immediate delivery, never queued.
        let idle = build_send_delivery_report(PromptDelivery::Queue, false, true, false, 0);
        assert_eq!(idle.delivery, "immediate");
        assert!(!idle.queued);
        assert!(!idle.target_was_busy);
        assert!(idle.delivery_note.is_none());

        // Busy target + queue + unwaited (e.g. CLI `session send` without `--steer`) -> explicitly warns.
        let busy_q = build_send_delivery_report(PromptDelivery::Queue, true, true, false, 2);
        assert_eq!(busy_q.delivery, "queued");
        assert!(busy_q.queued);
        assert!(busy_q.target_was_busy);
        assert_eq!(busy_q.queued_count, 2);
        assert!(
            busy_q
                .delivery_note
                .unwrap()
                .contains("has NOT been seen yet")
        );

        // Busy target + queue + waited, turn finished and queue drained -> no longer queued.
        let drained = build_send_delivery_report(PromptDelivery::Queue, true, true, true, 0);
        assert_eq!(drained.delivery, "queued");
        assert!(!drained.queued);
        assert!(drained.delivery_note.is_none());

        // Busy target + steer on native-steer backend -> steered without cancelling.
        let steered = build_send_delivery_report(PromptDelivery::Steer, true, true, true, 0);
        assert_eq!(steered.delivery, "steer");
        assert!(!steered.queued);
        assert!(steered.delivery_note.unwrap().contains("native lossless"));

        // Busy target + steer requested on non-steer backend -> downgraded honestly to queued.
        let downgraded = build_send_delivery_report(PromptDelivery::Steer, true, false, true, 1);
        assert_eq!(downgraded.delivery, "queued");
        assert!(downgraded.queued);
        assert!(!downgraded.supports_native_steer);
        assert!(
            downgraded
                .delivery_note
                .unwrap()
                .contains("does not support native mid-turn steering")
        );
    }

    #[test]
    fn completion_wakeup_skips_sigint_and_unchanged_stale_reply() {
        let turn2 = serde_json::json!({
            "status": "done",
            "turns": 2,
            "summary_id": "msg-297",
            "summary": "以下分为三部分...",
            "last_exit_code": 0,
        });
        let key2 = completion_wakeup_dedup_key(&turn2, None).expect("first reply emits wakeup");
        // Subsequent turn ended (turns=4) without producing any new assistant reply -> MUST NOT re-send!
        let stale_turn4 = serde_json::json!({
            "status": "done",
            "turns": 4,
            "summary_id": "msg-297",
            "summary": "以下分为三部分...",
            "last_exit_code": 0,
        });
        assert_eq!(completion_wakeup_dedup_key(&stale_turn4, Some(&key2)), None);
        // Interrupted turn (`SIGINT` = 130) -> MUST NOT wake parent even if reply changed.
        let interrupted = serde_json::json!({
            "status": "error",
            "turns": 3,
            "summary_id": "msg-300",
            "summary": "partial",
            "last_exit_code": 130,
        });
        assert_eq!(completion_wakeup_dedup_key(&interrupted, Some(&key2)), None);
        // Genuine new reply -> emits wakeup.
        let turn5 = serde_json::json!({
            "status": "done",
            "turns": 5,
            "summary_id": "msg-400",
            "summary": "新排查结果",
            "last_exit_code": 0,
        });
        assert!(completion_wakeup_dedup_key(&turn5, Some(&key2)).is_some());

        // Synchronous waiter delivery records the completion key so a late async `WorkersUpdated`
        // event does not double-deliver `[Subagent Turn Completed]` after `WaiterGuard` drops.
        let delivered: Arc<StdMutex<HashMap<String, (String, String)>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let running_snap = serde_json::json!({
            "status": "running",
            "turns": 1,
            "summary_id": "msg-10",
            "summary": "partial",
            "has_pending_approval": false,
        });
        record_delivered_completion_wakeup(&delivered, "s-child", &running_snap);
        assert!(delivered.lock().unwrap().is_empty());

        record_delivered_completion_wakeup(&delivered, "s-child", &turn5);
        let stored = delivered.lock().unwrap().get("s-child").cloned();
        assert_eq!(completion_wakeup_dedup_key(&turn5, stored.as_ref()), None);
    }

    #[test]
    fn send_prompt_origin_stamping_prevents_spoofing_and_tracks_remote_completion_seq() {
        let tmp =
            std::env::temp_dir().join(format!("ax-web-orig-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake_anix = tmp.join("fake-anix");
        std::fs::write(&fake_anix, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_anix, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let engine = workbench_host::WorkbenchEngine::start(workbench_host::EngineConfig {
            cwd: tmp.clone(),
            anix_bin: Some(fake_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(workbench_proto::ApprovalPolicy::Ask),
        })
        .expect("start engine");
        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        // 1. Direct local IPC (`host.web.sock`, MCP/CLI) without `x-anix-ingress: human` -> Agent.
        let bare_hdrs = HeaderMap::new();
        assert_eq!(
            resolve_send_prompt_origin(&state, &bare_hdrs, None, 0, None, None, None),
            workbench_proto::PromptOrigin::Agent {
                node_id: None,
                session_id: None,
                hop: 1,
                intent: None,
                message_id: None,
                in_reply_to: None,
            }
        );

        // 2. Trusted WebUI proxy (`x-anix-ingress: human`) with no cross-session fields -> Human.
        let mut human_hdrs = HeaderMap::new();
        human_hdrs.insert("x-anix-ingress", HeaderValue::from_static("human"));
        assert_eq!(
            resolve_send_prompt_origin(&state, &human_hdrs, None, 0, None, None, None),
            workbench_proto::PromptOrigin::Human
        );

        // 3. Even with `x-anix-ingress: human`, explicit `from_session` forces Agent provenance.
        assert_eq!(
            resolve_send_prompt_origin(
                &state,
                &human_hdrs,
                Some("s-caller"),
                0,
                Some(workbench_proto::AgentMessageIntent::Request),
                Some("pm_abc".into()),
                None,
            ),
            workbench_proto::PromptOrigin::Agent {
                node_id: None,
                session_id: Some("s-caller".into()),
                hop: 1,
                intent: Some(workbench_proto::AgentMessageIntent::Request),
                message_id: Some("pm_abc".into()),
                in_reply_to: None,
            }
        );

        // 4. Remote caller trying to spoof another node's prefix in `from_session` gets pinned
        //    strictly to cryptographically verified `x-anix-verified-caller`.
        let mut remote_hdrs = HeaderMap::new();
        remote_hdrs.insert(
            "x-anix-verified-caller",
            HeaderValue::from_static("real-admin"),
        );
        assert_eq!(
            resolve_send_prompt_origin(
                &state,
                &remote_hdrs,
                Some("spoofed-node:s-42"),
                1,
                Some(workbench_proto::AgentMessageIntent::Reply),
                Some("pm_r1".into()),
                Some("pm_orig".into()),
            ),
            workbench_proto::PromptOrigin::Agent {
                node_id: Some("real-admin".into()),
                session_id: Some("s-42".into()),
                hop: 2,
                intent: Some(workbench_proto::AgentMessageIntent::Reply),
                message_id: Some("pm_r1".into()),
                in_reply_to: Some("pm_orig".into()),
            }
        );

        // 5. `is_true_parent_owner` isolates third-party peer waits/sends from owning parent.
        assert!(is_true_parent_owner(
            &state,
            &bare_hdrs,
            Some("s-parent"),
            None,
            Some("s-parent"),
        ));
        assert!(!is_true_parent_owner(
            &state,
            &bare_hdrs,
            Some("s-other-peer"),
            None,
            Some("s-parent"),
        ));
        assert!(is_true_parent_owner(
            &state,
            &remote_hdrs,
            Some("real-admin:s-parent"),
            Some("real-admin"),
            Some("s-parent"),
        ));
        assert!(!is_true_parent_owner(
            &state,
            &remote_hdrs,
            Some("real-admin:s-other"),
            Some("real-admin"),
            Some("s-parent"),
        ));

        // 6. `PeerMessageGuard` deduplicates replies and rate-limits loops / identical bursts.
        let mut guard = PeerMessageGuard::default();
        let t0 = Instant::now();
        assert_eq!(
            guard.check_and_record(
                "local:s-a",
                "s-b",
                Some(workbench_proto::AgentMessageIntent::Reply),
                Some("pm_1"),
                "research summary",
                t0,
            ),
            PeerGuardOutcome::Allow
        );
        assert_eq!(
            guard.check_and_record(
                "local:s-a",
                "s-b",
                Some(workbench_proto::AgentMessageIntent::Reply),
                Some("pm_1"),
                "different text for same reply",
                t0 + Duration::from_secs(1),
            ),
            PeerGuardOutcome::DuplicateReply
        );
        assert!(matches!(
            guard.check_and_record(
                "local:s-a",
                "s-b",
                Some(workbench_proto::AgentMessageIntent::Request),
                None,
                "research summary",
                t0 + Duration::from_secs(2),
            ),
            PeerGuardOutcome::RateLimited(_)
        ));

        // 7. `strip_stale_summary_if_not_fresh` drops previous-turn summary on running/stale snaps.
        let pre = workbench_host::SessionDeliveryProbe {
            reply_seq: 47,
            completion_seq: 13,
            last_summary_id: Some("msg-2093".into()),
            ..Default::default()
        };
        let mut running_snap = serde_json::json!({
            "status": "running",
            "reply_seq": 47,
            "completion_seq": 13,
            "summary_id": "msg-2093",
            "summary": "stale previous reply"
        });
        strip_stale_summary_if_not_fresh(&mut running_snap, &pre);
        assert!(running_snap.get("summary").is_none());
        assert!(running_snap.get("summary_id").is_none());

        let mut fresh_snap = serde_json::json!({
            "status": "done",
            "reply_seq": 48,
            "completion_seq": 14,
            "summary_id": "msg-2110",
            "summary": "fresh training system research"
        });
        strip_stale_summary_if_not_fresh(&mut fresh_snap, &pre);
        assert_eq!(
            fresh_snap
                .get("summary")
                .and_then(serde_json::Value::as_str),
            Some("fresh training system research")
        );

        // 8. `remote_completion_seq` strictly reads persisted `completion_seq` (no legacy fallback).
        assert_eq!(
            remote_completion_seq(
                &serde_json::json!({ "completion_seq": 5, "reply_seq": 4, "turns": 3 })
            ),
            5
        );
        assert_eq!(
            remote_completion_seq(&serde_json::json!({ "reply_seq": 4, "turns": 3 })),
            0
        );
        assert_eq!(
            remote_completion_seq(&serde_json::json!({ "status": "error", "turns": 0 })),
            0
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn inflight_recovery_end_to_end_covers_bot_regular_sessions_and_all_three_guardrails() {
        use workbench_core::bots::{BotEventKind, BotMessageKind, BotSpec, BotStore};
        use workbench_core::inflight::{
            InflightRecoveryPolicy, InflightShutdownReason, InflightTurnRecord, load_inflight_turn,
            save_inflight_turn,
        };
        use workbench_host::{EngineConfig, WorkbenchEngine};
        use workbench_proto::{ApprovalPolicy, CreateSessionRequest};

        let tmp = std::env::temp_dir().join(format!(
            "anix-web-recovery-{}",
            uuid::Uuid::new_v4().simple()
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

        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        let bot_store = BotStore::open(tmp.join("bots"));
        let now_unix = 1_700_000_100i64;
        let policy = InflightRecoveryPolicy {
            auto_resume_sessions: true,
            auto_resume_bots: true,
            max_resume_attempts: 2,
            stale_after_secs: 1800,
            startup_delay_secs: 0,
        };

        let make_persisted_session = |title: &str| -> (String, std::path::PathBuf) {
            let created = engine
                .create_session(CreateSessionRequest {
                    cwd: Some(tmp.display().to_string()),
                    title: Some(title.to_owned()),
                    ..Default::default()
                })
                .expect("create session");
            let sid = created.session_id;
            let (dir, meta) = engine
                .session_meta_on_disk_or_open(&sid)
                .expect("session meta");
            let _ = workbench_core::session::ensure_dir_0700(&dir);
            let _ = workbench_core::session::save_session_meta(&dir, &meta);
            (sid, dir)
        };

        // Case 1: Bot session fresh restart -> enqueues CrashResume envelope & bumps attempts to 1.
        let (bot_ok_sid, bot_ok_dir) = make_persisted_session("[bot] Ops");
        let mut bot_ok = BotSpec::new("ops", "Ops Bot").unwrap();
        bot_ok.session_id = Some(bot_ok_sid.clone());
        bot_store.save(&bot_ok).unwrap();
        let rec_bot_ok = InflightTurnRecord {
            version: 1,
            turn_id: "turn_bot_ok".into(),
            session_id: bot_ok_sid.clone(),
            bot_id: Some("ops".into()),
            worker_id: "main".into(),
            started_at_unix: now_unix - 25,
            started_at: "2026-12-28T00:00:00Z".into(),
            interrupted_at_unix: Some(now_unix - 5),
            prompt_summary: "Finish cluster roll-out".into(),
            source: "bot:ops".into(),
            resume_attempts: 0,
            interrupted_by_user: false,
            shutdown_reason: Some(InflightShutdownReason::DaemonRestart),
            pending_resume_event_id: None,
            recovery_exhausted: false,
        };
        save_inflight_turn(&bot_ok_dir, &rec_bot_ok).unwrap();

        // Case 2: Bot session exceeding max_resume_attempts (Guardrail #1 circuit breaker).
        let (bot_cb_sid, bot_cb_dir) = make_persisted_session("[bot] LoopBot");
        let mut bot_cb = BotSpec::new("loopbot", "Loop Bot").unwrap();
        bot_cb.session_id = Some(bot_cb_sid.clone());
        bot_store.save(&bot_cb).unwrap();
        let rec_cb = InflightTurnRecord {
            turn_id: "turn_cb".into(),
            session_id: bot_cb_sid.clone(),
            bot_id: Some("loopbot".into()),
            resume_attempts: 2,
            ..rec_bot_ok.clone()
        };
        save_inflight_turn(&bot_cb_dir, &rec_cb).unwrap();

        // Case 3: Bot session stale (> 30m, Guardrail #2).
        let (bot_stale_sid, bot_stale_dir) = make_persisted_session("[bot] StaleBot");
        let mut bot_stale = BotSpec::new("stalebot", "Stale Bot").unwrap();
        bot_stale.session_id = Some(bot_stale_sid.clone());
        bot_store.save(&bot_stale).unwrap();
        let rec_stale = InflightTurnRecord {
            turn_id: "turn_stale".into(),
            session_id: bot_stale_sid.clone(),
            bot_id: Some("stalebot".into()),
            started_at_unix: now_unix - 3600,
            interrupted_at_unix: Some(now_unix - 2400), // 40m > 30m
            ..rec_bot_ok.clone()
        };
        save_inflight_turn(&bot_stale_dir, &rec_stale).unwrap();

        // Case 4: User-cancelled session (Guardrail #3).
        let (user_cancel_sid, user_cancel_dir) = make_persisted_session("User Cancelled");
        let rec_cancel = InflightTurnRecord {
            turn_id: "turn_cancel".into(),
            session_id: user_cancel_sid.clone(),
            bot_id: None,
            interrupted_by_user: true,
            ..rec_bot_ok.clone()
        };
        save_inflight_turn(&user_cancel_dir, &rec_cancel).unwrap();

        // Case 5: Regular session with per-session opt-out (`auto_resume = Some(false)`).
        let (opt_out_sid, opt_out_dir) = make_persisted_session("Opt Out Session");
        engine
            .set_session_auto_resume(&opt_out_sid, Some(false))
            .unwrap();
        let rec_opt_out = InflightTurnRecord {
            turn_id: "turn_optout".into(),
            session_id: opt_out_sid.clone(),
            bot_id: None,
            ..rec_bot_ok.clone()
        };
        save_inflight_turn(&opt_out_dir, &rec_opt_out).unwrap();

        // Case 6: Regular session eligible for auto-resume (default `auto_resume_sessions = true`).
        let (reg_sid, reg_dir) = make_persisted_session("Axen Bench");
        let rec_reg = InflightTurnRecord {
            turn_id: "turn_reg_01".into(),
            session_id: reg_sid.clone(),
            bot_id: None,
            ..rec_bot_ok.clone()
        };
        save_inflight_turn(&reg_dir, &rec_reg).unwrap();

        // Case 7: Bot session with leftover `inflight.json` whose turn ALREADY delivered a `BotSay`
        // (false-positive guard -> must silently clear checkpoint with 0 alerts & 0 envelopes!).
        let (bot_done_sid, bot_done_dir) = make_persisted_session("[bot] DeliveredBot");
        let mut bot_done = BotSpec::new("donebot", "Done Bot").unwrap();
        bot_done.session_id = Some(bot_done_sid.clone());
        bot_store.save(&bot_done).unwrap();
        let mut delivered_say = workbench_core::bots::BotMessage::new(
            "donebot",
            BotMessageKind::Proactive,
            "Task finished cleanly before restart.",
        );
        delivered_say.id = "bm_delivered_ok".into();
        delivered_say.ts = workbench_proto::unix_secs_to_rfc3339(now_unix - 10);
        engine.push_bot_say(&bot_done_sid, &delivered_say).unwrap();
        let rec_done = InflightTurnRecord {
            turn_id: "turn_done_bot".into(),
            session_id: bot_done_sid.clone(),
            bot_id: Some("donebot".into()),
            started_at_unix: now_unix - 120,
            ..rec_bot_ok.clone()
        };
        save_inflight_turn(&bot_done_dir, &rec_done).unwrap();

        let project_sessions_root = bot_ok_dir
            .parent()
            .expect("project session parent")
            .to_path_buf();

        let report = super::recovery::recover_inflight_turns_in_root(
            &state,
            &bot_store,
            &project_sessions_root,
            &policy,
            now_unix,
        );
        assert_eq!(report.resumed_bots, 1, "report={report:?}");
        assert_eq!(report.resumed_sessions, 1, "report={report:?}");
        assert_eq!(report.circuit_broken, 1, "report={report:?}");
        assert_eq!(report.stale_expired, 1, "report={report:?}");
        assert_eq!(report.skipped_user_cancelled, 1, "report={report:?}");
        assert_eq!(report.skipped_disabled, 1, "report={report:?}");
        assert_eq!(report.skipped_already_delivered, 1, "report={report:?}");
        assert!(report.errors.is_empty(), "errors={:?}", report.errors);

        // Verify Case 7 Delivered Bot silently cleared `inflight.json` with 0 messages/envelopes/notices!
        assert!(load_inflight_turn(&bot_done_dir).is_none());
        assert_eq!(bot_store.pending_inbox_count("donebot"), 0);
        assert!(bot_store.list_messages("donebot", 10).is_empty());

        // Also unit-test `is_inflight_turn_already_delivered` for regular sessions (completed
        // AssistantMessage vs followed by newer UserMessage).
        let reg_items = vec![workbench_proto::TimelineItem {
            seq: 1,
            id: "a1".into(),
            ts: workbench_proto::unix_secs_to_rfc3339(now_unix - 5),
            kind: workbench_proto::TimelineItemKind::AssistantMessage {
                worker_id: "main".into(),
                text: "All done.".into(),
                streaming: false,
                model: None,
                provider: None,
                input_tokens: None,
                output_tokens: None,
            },
        }];
        assert!(super::recovery::is_inflight_turn_already_delivered(
            &reg_items,
            false,
            now_unix - 30
        ));
        let mut reg_items_followup = reg_items;
        reg_items_followup.push(workbench_proto::TimelineItem {
            seq: 2,
            id: "u2".into(),
            ts: workbench_proto::unix_secs_to_rfc3339(now_unix - 2),
            kind: workbench_proto::TimelineItemKind::UserMessage {
                worker_id: "main".into(),
                text: "one more thing".into(),
                origin: Some(workbench_proto::PromptOrigin::Human),
                steering: false,
                media: Vec::new(),
                sender: None,
            },
        });
        assert!(!super::recovery::is_inflight_turn_already_delivered(
            &reg_items_followup,
            false,
            now_unix - 30
        ));

        // Verify Case 1 Bot received CrashResume envelope with carry-over metadata & concise prompt.
        let updated_bot_inflight = load_inflight_turn(&bot_ok_dir).expect("updated inflight");
        assert_eq!(updated_bot_inflight.resume_attempts, 1);
        assert!(updated_bot_inflight.pending_resume_event_id.is_some());
        // Second recovery pass while envelope is still in `inbox/new/` must NOT double-increment!
        let report2 = super::recovery::recover_inflight_turns_in_root(
            &state,
            &bot_store,
            &project_sessions_root,
            &policy,
            now_unix + 2,
        );
        assert_eq!(report2.skipped_already_queued, 1);
        assert_eq!(report2.resumed_bots, 0);

        let (_cur, env) = bot_store.claim_next_event("ops").expect("CrashResume queued");
        assert_eq!(env.kind, BotEventKind::CrashResume);
        let carry = super::recovery::extract_resume_carry_from_envelope(&env).expect("carry");
        assert_eq!(carry.turn_id, "turn_bot_ok");
        assert_eq!(carry.resume_attempts, 1);
        assert!(env.prompt.len() < 320);

        // Verify Case 2 Circuit Breaker cleared checkpoint, did NOT write fake English `Proactive`
        // to `messages.jsonl`, and wrote `NoticeSeverity::Error` directly into `bot_pure` timeline!
        assert!(load_inflight_turn(&bot_cb_dir).is_none());
        assert!(
            bot_store.list_messages("loopbot", 10).is_empty(),
            "CircuitBroken must NOT write fake English BotMessageKind::Proactive"
        );
        let cb_pure = engine
            .get_session_snapshot_no_focus(
                &bot_cb_sid,
                workbench_proto::SnapshotOptions {
                    view: workbench_proto::TimelineView::BotPure,
                    ..Default::default()
                },
            )
            .expect("cb bot_pure snapshot");
        assert!(
            cb_pure.timeline.items.iter().any(|it| matches!(
                &it.kind,
                workbench_proto::TimelineItemKind::Notice {
                    severity: workbench_proto::NoticeSeverity::Error,
                    text,
                    ..
                } if text.contains("crash-loop") || text.contains("automatic resume")
            )),
            "CircuitBroken must surface NoticeSeverity::Error in bot_pure: {:?}",
            cb_pure.timeline.items
        );

        // Verify Case 3 Stale TTL cleared checkpoint silently: 0 fake messages in `messages.jsonl`,
        // 0 noise in `bot_pure`, and only `NoticeSeverity::Info` in full process timeline!
        assert!(load_inflight_turn(&bot_stale_dir).is_none());
        assert!(
            bot_store.list_messages("stalebot", 10).is_empty(),
            "StaleExpired must NOT write fake English BotMessageKind::Proactive"
        );
        assert_eq!(bot_store.pending_inbox_count("stalebot"), 0);
        let stale_pure = engine
            .get_session_snapshot_no_focus(
                &bot_stale_sid,
                workbench_proto::SnapshotOptions {
                    view: workbench_proto::TimelineView::BotPure,
                    ..Default::default()
                },
            )
            .expect("stale bot_pure snapshot");
        assert!(
            stale_pure.timeline.items.is_empty(),
            "StaleExpired must NOT pollute bot_pure chat: {:?}",
            stale_pure.timeline.items
        );
        let stale_full = engine
            .get_session_snapshot_no_focus(
                &bot_stale_sid,
                workbench_proto::SnapshotOptions::default(),
            )
            .expect("stale full snapshot");
        assert!(
            stale_full.timeline.items.iter().any(|it| matches!(
                &it.kind,
                workbench_proto::TimelineItemKind::Notice {
                    severity: workbench_proto::NoticeSeverity::Info,
                    text,
                    ..
                } if text.contains("auto-resume window")
            )),
            "StaleExpired must log NoticeSeverity::Info in full process timeline"
        );

        // Verify Case 4 & 5 cleared checkpoints cleanly.
        assert!(load_inflight_turn(&user_cancel_dir).is_none());
        assert!(load_inflight_turn(&opt_out_dir).is_none());

        // Verify Case 6 Regular session preserved original `turn_id` and incremented `resume_attempts=1`.
        let reg_inflight = load_inflight_turn(&reg_dir).expect("regular session active inflight");
        assert_eq!(reg_inflight.turn_id, "turn_reg_01");
        assert_eq!(reg_inflight.resume_attempts, 1);

        // Verify HTTP endpoints `/api/daemon/drain`, `/api/daemon/inflight`, `/api/sessions/{id}/auto-resume`.
        let app = build_router(state);
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/daemon/drain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let b1 = axum::body::to_bytes(r1.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v1: serde_json::Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(v1["draining"], true);
        assert!(v1["busy_count"].as_u64().unwrap_or(0) >= 1);

        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/daemon/drain")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"draining":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let b2 = axum::body::to_bytes(r2.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(v2["draining"], false);

        let r3 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/sessions/{reg_sid}/auto-resume"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"auto_resume":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);
        let b3 = axum::body::to_bytes(r3.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v3: serde_json::Value = serde_json::from_slice(&b3).unwrap();
        assert_eq!(v3["auto_resume"], false);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&project_sessions_root);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn bot_unread_http_endpoints_track_proactive_messages_preview_and_mark_read() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        use workbench_proto::ApprovalPolicy;
        use workbench_core::bots::BotStore;
        use workbench_host::EngineConfig;

        let uniq = format!(
            "test-unread-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        );
        let tmp = std::env::temp_dir().join(format!("anix-bot-unread-http-{uniq}"));
        let _ = std::fs::create_dir_all(&tmp);

        struct CleanupBot {
            bot_id: String,
            tmp_dir: std::path::PathBuf,
        }
        impl Drop for CleanupBot {
            fn drop(&mut self) {
                let _ = BotStore::open_default().delete(&self.bot_id);
                let _ = std::fs::remove_dir_all(&self.tmp_dir);
            }
        }
        let _cleanup = CleanupBot {
            bot_id: uniq.clone(),
            tmp_dir: tmp.clone(),
        };

        let fake_anix = tmp.join("fake-anix.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &fake_anix,
                "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nexit 0\n",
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

        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let app = build_router(state);

        let gen0 = engine.bots_generation();

        // 1. Create a brand-new bot via POST /api/bots
        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/bots")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "id": uniq,
                            "name": "Unread Tester",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let gen1 = engine.bots_generation();
        assert!(gen1 > gen0, "creating a bot should bump bots_generation");

        // 2. Send a proactive message (`bot say`) via POST /api/bots/{id}/messages
        let msg_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/bots/{uniq}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "text": "## Deploy Done\nAll **3** nodes are green!",
                            "level": "ambient",
                            "silent": true,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(msg_resp.status(), StatusCode::CREATED);
        let msg_bytes = axum::body::to_bytes(msg_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let msg_json: serde_json::Value = serde_json::from_slice(&msg_bytes).unwrap();
        let msg_id = msg_json["message"]["id"].as_str().expect("message id").to_owned();
        let gen2 = engine.bots_generation();
        assert!(gen2 > gen1, "bot say should bump bots_generation for cross-node SSE");

        // 3. GET /api/bots reports unread_count = 1 + clean preview + timestamp
        let list_resp = app
            .clone()
            .oneshot(Request::builder().uri("/api/bots").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_bytes = axum::body::to_bytes(list_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let list_json: serde_json::Value = serde_json::from_slice(&list_bytes).unwrap();
        let entry = list_json["bots"]
            .as_array()
            .expect("bots array")
            .iter()
            .find(|b| b["bot"]["id"] == uniq)
            .expect("created bot in list");
        assert_eq!(entry["unread_count"], 1);
        assert_eq!(entry["last_message_id"], msg_id);
        assert!(entry["last_message_at"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(
            entry["last_message_preview"],
            "Deploy Done All 3 nodes are green!"
        );

        // 4. POST /api/bots/{id}/read clears unread_count to 0 and bumps bots_generation
        let read_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/bots/{uniq}/read"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "message_id": msg_id }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_resp.status(), StatusCode::OK);
        let read_bytes = axum::body::to_bytes(read_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let read_json: serde_json::Value = serde_json::from_slice(&read_bytes).unwrap();
        assert_eq!(read_json["ok"], true);
        assert_eq!(read_json["unread_count"], 0);
        assert!(engine.bots_generation() > gen2);

        // 5. Re-fetching GET /api/bots confirms persistent unread_count = 0 while preserving preview
        let list_resp2 = app
            .clone()
            .oneshot(Request::builder().uri("/api/bots").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(list_resp2.status(), StatusCode::OK);
        let list_bytes2 = axum::body::to_bytes(list_resp2.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let list_json2: serde_json::Value = serde_json::from_slice(&list_bytes2).unwrap();
        let entry2 = list_json2["bots"]
            .as_array()
            .expect("bots array")
            .iter()
            .find(|b| b["bot"]["id"] == uniq)
            .expect("created bot in list");
        assert_eq!(entry2["unread_count"], 0);
        assert_eq!(
            entry2["last_message_preview"],
            "Deploy Done All 3 nodes are green!"
        );

        engine.shutdown();
    }

    #[tokio::test]
    async fn bot_logical_routing_covers_cold_wake_rollover_reply_loop_disambiguation_and_fog_of_war() {
        use axum::body::Body;
        use axum::http::Request;
        use hive_auth::{NodeRole, Principal};
        use tower::ServiceExt;
        use workbench_core::bots::{BotExportScope, BotSpec, BotStore};
        use workbench_host::EngineConfig;
        use workbench_proto::{
            AgentMessageIntent, ApprovalPolicy, PromptDelivery, PromptOrigin,
            extract_framed_prompt,
        };

        // 1. Pure disambiguation / local-first routing matrix.
        assert_eq!(
            super::bots::resolve_cluster_bot_route(true, &["debian-dev".into(), "cdn-01".into()]),
            super::bots::ClusterBotRoute::Local,
            "local bot always wins when target omits node"
        );
        assert_eq!(
            super::bots::resolve_cluster_bot_route(false, &["debian-dev".into()]),
            super::bots::ClusterBotRoute::Remote("debian-dev".into())
        );
        assert_eq!(
            super::bots::resolve_cluster_bot_route(
                false,
                &["cdn-01".into(), "debian-dev".into()]
            ),
            super::bots::ClusterBotRoute::Ambiguous(vec!["cdn-01".into(), "debian-dev".into()])
        );
        assert_eq!(
            super::bots::resolve_cluster_bot_route(false, &[]),
            super::bots::ClusterBotRoute::NotFound
        );

        // 2. End-to-end Bot Front Door tests (isolated temp store & engine — zero host mutation).
        let uniq = format!(
            "test-route-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        );
        let tmp = std::env::temp_dir().join(format!("anix-bot-routing-{uniq}"));
        let _ = std::fs::create_dir_all(&tmp);
        let fake_anix = tmp.join("fake-anix.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &fake_anix,
                "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nexit 0\n",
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

        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        let store = BotStore::open(tmp.join("bots"));

        // Create a cold private Bot (`session_id = None`), a disabled Bot, and a public-card Bot.
        let mut ops_bot = BotSpec::new("ops", "Ops Bot").unwrap();
        ops_bot.export = BotExportScope::Private;
        ops_bot.binding.cwd = Some(tmp.clone());
        store.save(&ops_bot).unwrap();

        let mut disabled_bot = BotSpec::new("paused", "Paused Bot").unwrap();
        disabled_bot.enabled = false;
        disabled_bot.binding.cwd = Some(tmp.clone());
        store.save(&disabled_bot).unwrap();

        let mut pub_bot = BotSpec::new("public-card", "Public Card Bot").unwrap();
        pub_bot.export = BotExportScope::Public;
        pub_bot.binding.cwd = Some(tmp.clone());
        store.save(&pub_bot).unwrap();

        // Fog-of-War: non-admin Worker node MUST get 404 (not even existence leak) on `private` bot.
        let worker_principal = Principal::Node {
            node_id: "worker-1".into(),
            role: NodeRole::Worker,
            tags: Vec::new(),
            trust_domain: hive_auth::TRUST_DOMAIN_LOCAL.into(),
        };
        let r_fow = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            HeaderMap::new(),
            worker_principal.clone(),
            "ops".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "probe private bot".into(),
                from_session: Some("s-worker".into()),
                hop: 0,
                intent: Some(AgentMessageIntent::Notice),
                message_id: None,
                dedup_key: None,
                in_reply_to: None,
                delivery: None,
                wait_s: None,
                source: None,
            },
        )
        .await;
        assert_eq!(r_fow.status(), StatusCode::NOT_FOUND);

        // Fog-of-War: external public-domain caller can see `public` card but gets 403 on messaging its session.
        let public_user = Principal::User {
            subject: "anon-ext".into(),
            issuer: "https://idp.example".into(),
            display_name: "Anon External".into(),
            email: None,
            org: None,
            roles: vec!["member".into()],
            trust_domain: "public".into(),
            provider: "oidc".into(),
        };
        let r_pub = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            HeaderMap::new(),
            public_user,
            "public-card".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "hello".into(),
                from_session: Some("s-ext".into()),
                hop: 0,
                intent: Some(AgentMessageIntent::Notice),
                message_id: None,
                dedup_key: None,
                in_reply_to: None,
                delivery: None,
                wait_s: None,
                source: None,
            },
        )
        .await;
        assert_eq!(r_pub.status(), StatusCode::FORBIDDEN);

        // Disabled bot must reject with 409 Conflict even for LocalOwner.
        let r_disabled = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            HeaderMap::new(),
            Principal::LocalOwner,
            "paused".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "wake up".into(),
                from_session: Some("s-boss".into()),
                hop: 0,
                intent: Some(AgentMessageIntent::Notice),
                message_id: None,
                dedup_key: None,
                in_reply_to: None,
                delivery: None,
                wait_s: None,
                source: None,
            },
        )
        .await;
        assert_eq!(r_disabled.status(), StatusCode::CONFLICT);

        // Cold-start wake + bidirectional `reply_to` & `message_id` stamping via Bot Front Door!
        let mut remote_hdrs = HeaderMap::new();
        remote_hdrs.insert("x-anix-verified-caller", "debian-dev".parse().unwrap());
        remote_hdrs.insert("x-anix-verified-role", "admin".parse().unwrap());
        let r_cold = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            remote_hdrs.clone(),
            Principal::LocalOwner,
            "ops".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "deploy staging now".into(),
                from_session: Some("bot:anix-agent".into()),
                hop: 0,
                intent: Some(AgentMessageIntent::Request),
                message_id: None,
                dedup_key: None,
                in_reply_to: None,
                delivery: Some(PromptDelivery::Steer),
                wait_s: None,
                source: Some("mcp:send".into()),
            },
        )
        .await;
        assert_eq!(r_cold.status(), StatusCode::OK);
        let cold_body = axum::body::to_bytes(r_cold.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let cold_json: serde_json::Value = serde_json::from_slice(&cold_body).unwrap();
        assert_eq!(cold_json["ok"], true);
        assert_eq!(cold_json["id"], "bot:ops");
        assert_eq!(cold_json["bot_id"], "ops");
        assert_eq!(cold_json["wake_count"], 1);
        assert_eq!(cold_json["reply_to"], "debian-dev/bot:anix-agent");
        let first_sid = cold_json["session_id"].as_str().expect("created session_id").to_owned();
        let issued_mid = cold_json["message_id"].as_str().expect("issued message_id").to_owned();
        assert!(issued_mid.starts_with("pm_"));

        // Verify persisted BotSpec updated `session_id`, `wake_count`, `last_wake_at`, and archived Maildir!
        let reloaded = store.load("ops").unwrap();
        assert_eq!(reloaded.session_id.as_deref(), Some(first_sid.as_str()));
        assert_eq!(reloaded.wake_count, 1);
        assert!(reloaded.last_wake_at.is_some());
        assert_eq!(store.pending_inbox_count("ops"), 0);
        let done_count = std::fs::read_dir(store.inbox_dir("ops").join("done"))
            .map(|rd| rd.flatten().count())
            .unwrap_or(0);
        assert_eq!(done_count, 1, "Maildir envelope should be archived to inbox/done/");

        // Verify delivered prompt carries `[Anix Peer Agent Message]` + verified `reply_to` + `message_id`!
        let first_snap = engine
            .get_session_snapshot_no_focus(&first_sid, SnapshotOptions::default())
            .expect("first snap");
        let first_prompt_text = first_snap
            .timeline
            .items
            .iter()
            .find_map(|item| match &item.kind {
                workbench_proto::TimelineItemKind::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("delivered user message in timeline");
        assert!(first_prompt_text.contains("deploy staging now"));
        let expected_origin = PromptOrigin::Agent {
            node_id: Some("debian-dev".into()),
            session_id: Some("bot:anix-agent".into()),
            hop: 1,
            intent: Some(AgentMessageIntent::Request),
            message_id: Some(issued_mid.clone()),
            in_reply_to: None,
        };
        let framed = workbench_proto::format_model_prompt(&expected_origin, "deploy staging now");
        assert!(framed.contains("\"reply_to\":\"debian-dev/bot:anix-agent\""));
        assert_eq!(
            extract_framed_prompt(&framed),
            Some((expected_origin, "deploy staging now".into()))
        );

        // Self-send guard: `ops` sending to itself via `bot:ops` or its own `session_id` must fail with 400.
        let r_self = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            HeaderMap::new(),
            Principal::LocalOwner,
            "ops".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "loop".into(),
                from_session: Some(first_sid.clone()),
                hop: 0,
                intent: Some(AgentMessageIntent::Request),
                message_id: None,
                dedup_key: None,
                in_reply_to: None,
                delivery: None,
                wait_s: None,
                source: None,
            },
        )
        .await;
        assert_eq!(r_self.status(), StatusCode::BAD_REQUEST);

        // Simulate `rollover`: point `ops` to a brand-new working session `second_sid`, then send again via `bot:ops`!
        let second_created = engine
            .create_session(workbench_proto::CreateSessionRequest {
                cwd: Some(tmp.display().to_string()),
                title: Some("[bot] Ops Bot (rolled)".into()),
                source: Some("bot:ops".into()),
                ..Default::default()
            })
            .expect("create rolled session");
        let second_sid = second_created.session_id;
        assert_ne!(first_sid, second_sid);
        let mut rolled = store.load("ops").unwrap();
        rolled.previous_session_ids.push(first_sid.clone());
        rolled.session_id = Some(second_sid.clone());
        store.save(&rolled).unwrap();

        let r_post_rollover = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            HeaderMap::new(),
            Principal::LocalOwner,
            "ops".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "follow-up after rollover".into(),
                from_session: Some("s-caller".into()),
                hop: 0,
                intent: Some(AgentMessageIntent::Reply),
                message_id: None,
                dedup_key: None,
                in_reply_to: Some("pm_orig_1".into()),
                delivery: Some(PromptDelivery::Queue),
                wait_s: None,
                source: None,
            },
        )
        .await;
        assert_eq!(r_post_rollover.status(), StatusCode::OK);
        let roll_body = axum::body::to_bytes(r_post_rollover.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let roll_json: serde_json::Value = serde_json::from_slice(&roll_body).unwrap();
        assert_eq!(roll_json["session_id"], second_sid);
        assert_eq!(roll_json["wake_count"], 2);

        // Duplicate reply with identical `in_reply_to` must be deduplicated cleanly by PeerMessageGuard.
        let r_dup = super::bots::deliver_bot_send_in_store(
            state.clone(),
            store.clone(),
            HeaderMap::new(),
            Principal::LocalOwner,
            "ops".into(),
            super::bots::BotSendRequest {
                target: None,
                node: None,
                text: "duplicate reply".into(),
                from_session: Some("s-caller".into()),
                hop: 0,
                intent: Some(AgentMessageIntent::Reply),
                message_id: None,
                dedup_key: None,
                in_reply_to: Some("pm_orig_1".into()),
                delivery: Some(PromptDelivery::Queue),
                wait_s: None,
                source: None,
            },
        )
        .await;
        assert_eq!(r_dup.status(), StatusCode::OK);
        let dup_body = axum::body::to_bytes(r_dup.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let dup_json: serde_json::Value = serde_json::from_slice(&dup_body).unwrap();
        assert_eq!(dup_json["duplicate_reply"], true);

        // Verify HTTP `/api/cluster/bots` and `/api/cluster/bots/send` (404 on unknown bot).
        let app = build_router(state);
        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/cluster/bots")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);

        let missing_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/cluster/bots/send")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "target": "bot:nonexistent-xyz-999",
                            "text": "hello",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

        // Clean up temp sessions & temp directory.
        let first_dir = engine
            .session_meta_on_disk_or_open(&first_sid)
            .map(|(d, _)| d);
        let project_root = first_dir
            .as_deref()
            .and_then(|d| d.parent())
            .map(|p| p.to_path_buf());
        engine.shutdown();
        if let Some(root) = project_root {
            let _ = std::fs::remove_dir_all(root);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn session_http_and_ws_filter_bot_pure_view_cleanly() {
        use tower::ServiceExt;
        use workbench_core::bots::{BotMessage, BotMessageKind};
        use workbench_host::EngineConfig;
        use workbench_proto::{
            ApprovalPolicy, CreateSessionRequest, DeltaField, ServerEvent, TimelineItem,
            TimelineItemKind, TimelinePatch, TimelineView, filter_server_event_for_view,
        };

        let tmp = std::env::temp_dir().join(format!(
            "ax-bot-pure-http-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake_anix = tmp.join("fake-anix.sh");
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
        .expect("engine");

        let created = engine
            .create_session(CreateSessionRequest {
                cwd: Some(tmp.display().to_string()),
                title: Some("[bot] Pure HTTP Test".into()),
                source: Some("bot:pure-http-test".into()),
                ..Default::default()
            })
            .expect("create session");
        let sid = created.session_id;

        let mut msg1 = BotMessage::new("pure-http-test", BotMessageKind::Proactive, "first say");
        msg1.id = "bm_http_1".into();
        engine.push_bot_say(&sid, &msg1).expect("push bot say 1");

        let mut msg2 = BotMessage::new("pure-http-test", BotMessageKind::Proactive, "second say");
        msg2.id = "bm_http_2".into();
        engine.push_bot_say(&sid, &msg2).expect("push bot say 2");

        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let app = build_router(state.clone());

        // 1. GET /api/sessions/{id}?view=bot_pure&limit_items=1 returns view="bot_pure", truncated=true, 1 item.
        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{sid}?view=bot_pure&limit_items=1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_body = axum::body::to_bytes(get_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap_json: serde_json::Value = serde_json::from_slice(&get_body).unwrap();
        assert_eq!(snap_json["timeline"]["view"], "bot_pure");
        assert_eq!(snap_json["timeline"]["truncated"], true);
        assert_eq!(snap_json["timeline"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(snap_json["timeline"]["items"][0]["kind"], "bot_say");
        assert_eq!(
            snap_json["timeline"]["items"][0]["message_id"],
            "bm_http_2"
        );

        let before_id = snap_json["timeline"]["items"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // 2. GET /api/sessions/{id}/history?view=bot_pure&before_id=... paginates cleanly.
        let hist_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/sessions/{sid}/history?view=bot_pure&before_id={before_id}&limit_items=5"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hist_resp.status(), StatusCode::OK);
        let hist_body = axum::body::to_bytes(hist_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let hist_json: serde_json::Value = serde_json::from_slice(&hist_body).unwrap();
        assert_eq!(hist_json["has_more"], false);
        assert_eq!(hist_json["items"].as_array().unwrap().len(), 1);
        assert_eq!(hist_json["items"][0]["message_id"], "bm_http_1");

        // 3. Verify WS ServerEvent view filtering drops tool_call/append_delta and preserves BotSay + DraftUpdated.
        let tool_ev = ServerEvent::TimelinePatches {
            session_id: sid.clone(),
            patches: vec![
                TimelinePatch::Append {
                    item: TimelineItem {
                        seq: 10,
                        id: "tc-1".into(),
                        ts: "2026-12-28T10:00:00Z".into(),
                        kind: TimelineItemKind::ToolCall {
                            tool_call_id: "tc-1".into(),
                            worker_id: "main".into(),
                            name: "shell".into(),
                            cmd: "echo hi".into(),
                            input: None,
                            output: None,
                            exit_code: Some(0),
                            turn_id: Some(1),
                            duration_ms: Some(10),
                            running: false,
                            waiting: false,
                            omitted_bytes: None,
                            meta: None,
                        },
                    },
                },
                TimelinePatch::AppendDelta {
                    seq: 11,
                    id: "as-1".into(),
                    field: DeltaField::AssistantText,
                    delta: "hidden".into(),
                },
            ],
        };
        assert!(filter_server_event_for_view(tool_ev, TimelineView::BotPure).is_none());

        let draft_ev = ServerEvent::DraftUpdated {
            session_id: sid.clone(),
            text: "".into(),
            rev: 2,
            source_client_id: None,
        };
        assert!(filter_server_event_for_view(draft_ev, TimelineView::BotPure).is_some());

        // 4. Verify `GET /api/bots/{id}?include_messages=0` omits messages while default includes them,
        //    and `POST /api/bots/{id}/rollover` does NOT double-write `ArchiveUser` into `messages.jsonl`.
        let bots_tmp = tmp.join("isolated-bots");
        let bot_store = workbench_core::bots::BotStore::open(bots_tmp);
        let mut spec = workbench_core::bots::BotSpec::new("slim-bot", "Slim Bot").unwrap();
        spec.session_id = Some(sid.clone());
        bot_store.save(&spec).unwrap();
        let mut bm = BotMessage::new("slim-bot", BotMessageKind::Proactive, "hello outbox");
        bm.session_id = Some(sid.clone());
        bot_store.append_message(&bm).unwrap();

        // Directly verify Axum query extraction for `GetBotQuery` (`include_messages=0` vs omitted).
        let uri_omit: axum::http::Uri = "/api/bots/slim-bot?include_messages=0".parse().unwrap();
        let q_omit: axum::extract::Query<super::bots::GetBotQuery> =
            axum::extract::Query::try_from_uri(&uri_omit).unwrap();
        assert_eq!(q_omit.0.include_messages, Some(false));
        let uri_def: axum::http::Uri = "/api/bots/slim-bot".parse().unwrap();
        let q_default: axum::extract::Query<super::bots::GetBotQuery> =
            axum::extract::Query::try_from_uri(&uri_def).unwrap();
        assert_eq!(q_default.0.include_messages, None);

        // 5. Verify corrupted `bot.toml` returns 422 with `invalid bot.toml` diagnostics in
        //    `deliver_bot_send_in_store` for admin callers (never silently swallowed or queued).
        let bad_dir = tmp.join("isolated-bots").join("broken-h100");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(
            bad_dir.join("bot.toml"),
            "id = \"broken-h100\"\nname = \"bad\\q_escape\"\n",
        )
        .unwrap();
        let bad_store = workbench_core::bots::BotStore::open(tmp.join("isolated-bots"));
        assert_eq!(bad_store.scan_invalid_configs().len(), 1);
        let send_req: super::bots::BotSendRequest = serde_json::from_value(serde_json::json!({
            "text": "hello broken bot"
        }))
        .unwrap();
        let bad_resp = super::bots::deliver_bot_send_in_store(
            state.clone(),
            bad_store,
            HeaderMap::new(),
            hive_auth::Principal::LocalOwner,
            "broken-h100".into(),
            send_req,
        )
        .await;
        assert_eq!(bad_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bad_bytes = axum::body::to_bytes(bad_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let bad_json: serde_json::Value = serde_json::from_slice(&bad_bytes).unwrap();
        assert!(
            bad_json["error"]
                .as_str()
                .unwrap_or("")
                .contains("invalid bot.toml"),
            "expected invalid bot.toml error, got {bad_json}"
        );

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn bot_recover_replays_unanswered_prompt_without_duplicate_human_bubble_and_bot_pure_surfaces_error()
    {
        use workbench_core::bots::{BotMessage, BotMessageKind};
        use workbench_host::EngineConfig;
        use workbench_proto::{
            ApprovalPolicy, CreateSessionRequest, NoticeSeverity, TimelineItem, TimelineItemKind,
            TimelinePatch, TimelineView,
        };

        let tmp = std::env::temp_dir().join(format!(
            "ax-bot-recover-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake_anix = tmp.join("fake-anix.sh");
        std::fs::write(&fake_anix, "#!/bin/sh\nsleep 0.05\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fake_anix, std::fs::Permissions::from_mode(0o755));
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
        .expect("engine");
        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        // 1. Verify `filter_server_event_for_view(..., BotPure)` forwards Error notices while
        //    still filtering routine Warning / Info / Muted notices.
        let err_ev = ServerEvent::TimelinePatches {
            session_id: "s-err".into(),
            patches: vec![
                TimelinePatch::Append {
                    item: TimelineItem {
                        seq: 1,
                        id: "n-err".into(),
                        ts: "2026-12-28T15:03:00Z".into(),
                        kind: TimelineItemKind::Notice {
                            worker_id: Some("main".into()),
                            severity: NoticeSeverity::Error,
                            text: "✗ [main] provider error: failed to construct executor".into(),
                        },
                    },
                },
                TimelinePatch::Append {
                    item: TimelineItem {
                        seq: 2,
                        id: "n-warn".into(),
                        ts: "2026-12-28T15:03:01Z".into(),
                        kind: TimelineItemKind::Notice {
                            worker_id: Some("main".into()),
                            severity: NoticeSeverity::Warning,
                            text: "⚠ routine warning".into(),
                        },
                    },
                },
            ],
        };
        match workbench_proto::filter_server_event_for_view(err_ev, TimelineView::BotPure) {
            Some(ServerEvent::TimelinePatches { patches, .. }) => {
                assert_eq!(patches.len(), 1, "only Error notice should pass BotPure filter");
            }
            other => panic!("expected filtered TimelinePatches, got {other:?}"),
        }

        // 2. Create a Bot + bound session + 1 human prompt (unanswered by BotSay).
        let bot_store = workbench_core::bots::BotStore::open(tmp.join("isolated-bots"));
        let sess_snap = engine
            .create_session(CreateSessionRequest {
                title: Some("509".into()),
                cwd: Some(tmp.display().to_string()),
                source: Some("bot:bot-509".into()),
                muted_in_sidebar: true,
                ..Default::default()
            })
            .expect("create bot session");
        let sid = sess_snap.session_id.clone();

        let mut bot_spec = workbench_core::bots::BotSpec::new("bot-509", "509").expect("spec");
        bot_spec.session_id = Some(sid.clone());
        bot_store.save(&bot_spec).expect("save bot");

        engine
            .submit_prompt(
                workbench_host::PromptSubmission {
                    session_id: sid.clone(),
                    worker_id: Some("main".into()),
                    text: "请帮我查一下今天的日志".into(),
                    media_ids: Vec::new(),
                    local_media: Vec::new(),
                    delivery: workbench_proto::PromptDelivery::Queue,
                    message_id: None,
                    visual_ui: None,
                },
                workbench_proto::PromptOrigin::Human,
            )
            .expect("submit human prompt");

        // 3. Trigger recover with `retry_last_prompt = true` -> MUST replay unanswered prompt
        //    WITHOUT duplicating the human bubble in `timeline`!
        let resp = super::bots::recover_bot_in_store(
            state.clone(),
            bot_store.clone(),
            hive_auth::Principal::LocalOwner,
            "bot-509".into(),
            true,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["bot_id"], "bot-509");
        assert_eq!(body["session_id"], sid);
        assert_eq!(body["retried"], true);

        let pure_snap = engine
            .get_session_snapshot_no_focus(
                &sid,
                workbench_proto::SnapshotOptions {
                    view: TimelineView::BotPure,
                    ..Default::default()
                },
            )
            .expect("pure snapshot");
        let human_count = pure_snap
            .timeline
            .items
            .iter()
            .filter(|it| {
                matches!(
                    &it.kind,
                    TimelineItemKind::UserMessage { text, .. }
                        if text.contains("请帮我查一下今天的日志")
                )
            })
            .count();
        assert_eq!(
            human_count, 1,
            "recover retry MUST NOT create a duplicate human bubble in timeline"
        );

        // 4. Once a BotSay reply is recorded after the human prompt, recover must NOT re-trigger retry.
        let mut reply_msg = BotMessage::new("bot-509", BotMessageKind::Proactive, "已查完日志，服务健康。");
        reply_msg.id = "bm_answered_1".into();
        engine.push_bot_say(&sid, &reply_msg).expect("push bot say");
        let resp2 = super::bots::recover_bot_in_store(
            state.clone(),
            bot_store,
            hive_auth::Principal::LocalOwner,
            "bot-509".into(),
            true,
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::OK);
        let bytes2 = axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body2: serde_json::Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(body2["ok"], true);
        assert_eq!(body2["retried"], false);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn startup_recovery_wakes_regular_session_pending_inbox_without_duplicating_inflight_and_bot_send_dedups()
    {
        use workbench_core::bots::BotSpec;
        use workbench_core::inflight::{
            InflightRecoveryPolicy, InflightTurnRecord, save_inflight_turn,
        };
        use workbench_host::EngineConfig;
        use workbench_proto::{ApprovalPolicy, CreateSessionRequest};

        let tmp = std::env::temp_dir().join(format!(
            "ax-inbox-rec-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake_anix = tmp.join("fake-anix.sh");
        std::fs::write(&fake_anix, "#!/bin/sh\nsleep 0.4\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fake_anix, std::fs::Permissions::from_mode(0o755));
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
        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        let bot_store = workbench_core::bots::BotStore::open(tmp.join("bots"));

        // Helper to create a persisted regular session on disk (with no running worker yet).
        let make_cold_regular = |title: &str| -> (String, std::path::PathBuf) {
            let snap = engine
                .create_session(CreateSessionRequest {
                    title: Some(title.into()),
                    cwd: Some(tmp.display().to_string()),
                    ..Default::default()
                })
                .expect("create session");
            let sid = snap.session_id;
            let (dir, mut meta) = engine
                .session_meta_on_disk_or_open(&sid)
                .expect("session dir");
            meta.updated_at = workbench_core::session::now_rfc3339();
            std::fs::create_dir_all(dir.join("inbox").join("new")).unwrap();
            workbench_core::session::save_session_meta(&dir, &meta).unwrap();
            (sid, dir)
        };

        let now_unix = workbench_proto::now_unix_secs();

        // 1. Regular session with fresh unread prompt in `inbox/new/` (NO `inflight.json`) -> MUST wake!
        let (sid_inbox_only, dir_inbox_only) = make_cold_regular("Queued Regular Session");
        std::fs::write(
            dir_inbox_only.join("inbox/new/0001_msg.eml"),
            "Anix-Message-Id: pm_queued_1\nAnix-From: peer\n\nPlease run post-restart check",
        )
        .unwrap();

        // 2. Regular session with ONLY a `set_config` control file -> must NOT wake.
        let (_sid_ctrl, dir_ctrl) = make_cold_regular("Control Only Session");
        std::fs::write(
            dir_ctrl.join("inbox/new/0001_ctrl.eml"),
            "Anix-Control: set_config\n\n{}",
        )
        .unwrap();

        // 3. Regular session ALREADY covered by `inflight.json` (user-cancelled) + unread `inbox/new/`
        //    -> must NOT double-wake!
        let (sid_cancel, dir_cancel) = make_cold_regular("Cancelled With Inbox");
        std::fs::write(
            dir_cancel.join("inbox/new/0001_msg.eml"),
            "Anix-Message-Id: pm_cancel_1\n\nShould stay skipped",
        )
        .unwrap();
        let mut rec_cancel = InflightTurnRecord::start(
            "turn_cancel_inbox",
            sid_cancel.clone(),
            None,
            "main",
            "cancelled",
            "human",
            now_unix - 10,
            None,
        );
        rec_cancel.interrupted_by_user = true;
        save_inflight_turn(&dir_cancel, &rec_cancel).unwrap();

        let project_root = dir_inbox_only.parent().unwrap().to_path_buf();
        let policy = InflightRecoveryPolicy {
            auto_resume_bots: true,
            auto_resume_sessions: true,
            max_resume_attempts: 2,
            stale_after_secs: 1800,
            startup_delay_secs: 0,
        };
        let report = super::recovery::recover_inflight_turns_in_root(
            &state,
            &bot_store,
            &project_root,
            &policy,
            now_unix,
        );
        assert_eq!(report.skipped_user_cancelled, 1, "report={report:?}");
        assert_eq!(
            report.resumed_inbox_sessions, 1,
            "only the fresh non-cancelled inbox session should wake: report={report:?}"
        );
        assert!(report.errors.is_empty(), "errors={:?}", report.errors);

        // Verify worker was actually spawned for `sid_inbox_only`!
        let (is_open, _) = engine.session_live_state(&sid_inbox_only);
        assert!(is_open, "recovered inbox session must be loaded");

        // 4. Verify `deliver_bot_send_in_store` deduplicates replayed `message_id` / `dedup_key`
        //    idempotently (protects against outbox retry duplicate execution).
        let bot_spec = BotSpec::new("idem-bot", "Idempotent Bot").unwrap();
        bot_store.save(&bot_spec).unwrap();
        let mk_req = || -> super::bots::BotSendRequest {
            serde_json::from_value(serde_json::json!({
                "text": "deliver once across retries",
                "message_id": "pm_outbox_idem_42",
                "dedup_key": "bot-send:pm_outbox_idem_42",
                "intent": "notice"
            }))
            .unwrap()
        };
        let r1 = super::bots::deliver_bot_send_in_store(
            state.clone(),
            bot_store.clone(),
            HeaderMap::new(),
            hive_auth::Principal::LocalOwner,
            "idem-bot".into(),
            mk_req(),
        )
        .await;
        assert_eq!(r1.status(), StatusCode::OK);
        let r2 = super::bots::deliver_bot_send_in_store(
            state.clone(),
            bot_store.clone(),
            HeaderMap::new(),
            hive_auth::Principal::LocalOwner,
            "idem-bot".into(),
            mk_req(),
        )
        .await;
        assert_eq!(r2.status(), StatusCode::OK);
        let b2 = axum::body::to_bytes(r2.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j2: serde_json::Value = serde_json::from_slice(&b2).unwrap();
        assert_eq!(j2["ok"], true);
        assert_eq!(j2["deduplicated"], true);
        assert_eq!(j2["idempotent_replay"], true);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn api_list_plugins_returns_sanitized_ui_slots_dto() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-web-ui-slots-api-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let plugins_dir = tmp.join("plugins");
        let ok_dir = plugins_dir.join("voice-slot");
        std::fs::create_dir_all(ok_dir.join("ui")).unwrap();
        std::fs::write(ok_dir.join("ui/mic.html"), "<p>mic</p>").unwrap();
        std::fs::write(
            ok_dir.join("manifest.json"),
            r#"{
              "id": "voice-slot",
              "name": "Voice Slot",
              "version": "1.2.0",
              "ui_slots": {
                "composer_actions": [
                  {
                    "id": "mic",
                    "label": "Voice",
                    "icon": "mic",
                    "align": "right",
                    "mobile_pinned": true,
                    "when": "conversations",
                    "kind": "popover_iframe",
                    "entry_path": "ui/mic.html",
                    "width": 280,
                    "height": 220,
                    "permissions": ["microphone", "composer:send"]
                  },
                  {
                    "id": "blocked-escape",
                    "label": "Blocked",
                    "kind": "post",
                    "endpoint": "/api/sessions/s-1/send"
                  }
                ],
                "composer_file_ingest": {
                  "endpoint": "/ingest",
                  "accept": ["*"],
                  "mode": "intercept"
                },
                "composer_slash": [
                  {
                    "command": "/note",
                    "description": "Quick note",
                    "endpoint": "/slash/note"
                  }
                ],
                "status_bar": {
                  "path": "/status",
                  "interval_secs": 2,
                  "when": "all"
                },
                "conversation_provider": {
                  "list_path": "conversations",
                  "messages_path": "conversations/{id}/messages",
                  "send_path": "conversations/{id}/send",
                  "mark_read_path": "conversations/{id}/read",
                  "events_ws_path": "events/ws"
                }
              }
            }"#,
        )
        .unwrap();

        let legacy_dir = plugins_dir.join("legacy-plain");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(
            legacy_dir.join("manifest.json"),
            r#"{ "id": "legacy-plain", "name": "Legacy Plain" }"#,
        )
        .unwrap();

        let engine = WorkbenchEngine::start(workbench_host::EngineConfig {
            cwd: tmp.clone(),
            anix_bin: None,
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(workbench_proto::ApprovalPolicy::Auto),
        })
        .expect("start engine");
        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                plugins_dir.clone(),
                tmp.join("plugin-permissions.json"),
                tmp.join("store"),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        let resp = super::plugins::api_list_plugins_in_dir(
            state,
            plugins_dir,
            HeaderMap::new(),
            TokenQuery { token: None },
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], true);
        let list = json["plugins"].as_array().expect("plugins array");
        assert_eq!(list.len(), 2);

        let legacy = list
            .iter()
            .find(|p| p["id"] == "legacy-plain")
            .expect("legacy plugin");
        assert!(legacy["ui_slots"].is_null());

        let voice = list
            .iter()
            .find(|p| p["id"] == "voice-slot")
            .expect("voice plugin");
        let slots = &voice["ui_slots"];
        assert!(slots.is_object());
        let actions = slots["composer_actions"].as_array().expect("actions");
        assert_eq!(actions.len(), 1, "unsafe /api/sessions action must be rejected");
        assert_eq!(actions[0]["id"], "mic");
        assert_eq!(actions[0]["mobile_pinned"], true);
        assert_eq!(actions[0]["entry_path"], "ui/mic.html");
        assert_eq!(slots["composer_file_ingest"]["endpoint"], "/ingest");
        assert_eq!(slots["composer_slash"][0]["command"], "/note");
        assert_eq!(slots["status_bar"]["path"], "/status");
        assert_eq!(slots["status_bar"]["interval_secs"], 5);
        assert_eq!(slots["conversation_provider"]["list_path"], "/conversations");
        assert_eq!(
            slots["conversation_provider"]["messages_path"],
            "/conversations/{id}/messages"
        );
        assert_eq!(
            slots["conversation_provider"]["send_path"],
            "/conversations/{id}/send"
        );
        assert_eq!(
            slots["conversation_provider"]["mark_read_path"],
            "/conversations/{id}/read"
        );
        assert_eq!(
            slots["conversation_provider"]["events_ws_path"],
            "/events/ws"
        );

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn ws_send_prompt_and_http_fallback_deduplicate_by_client_message_id() {
        let tmp = std::env::temp_dir().join(format!(
            "anix_ws_send_dedup_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake_anix = tmp.join("fake-anix.sh");
        std::fs::write(&fake_anix, "#!/bin/sh\nsleep 0.05\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_anix).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_anix, perms).unwrap();
        }
        let engine = WorkbenchEngine::start(workbench_host::EngineConfig {
            cwd: tmp.clone(),
            anix_bin: Some(fake_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(workbench_proto::ApprovalPolicy::Auto),
        })
        .expect("start engine");
        let snap = engine
            .create_session(workbench_proto::CreateSessionRequest {
                title: Some("ws-dedup-test".into()),
                cwd: Some(tmp.display().to_string()),
                ..Default::default()
            })
            .expect("create session");
        let sid = snap.session_id.clone();

        // 1. Hot-WS `ClientCommand::SendPrompt` carrying `client_message_id`
        let ws_cmd: workbench_proto::ClientCommand = serde_json::from_value(serde_json::json!({
            "type": "send_prompt",
            "session_id": sid,
            "text": "hello weak network",
            "delivery": "steer",
            "client_message_id": "cm_hotws_fallback_01"
        }))
        .expect("parse ws send_prompt");
        let (session_id, worker_id, text, media_ids, local_media, delivery, visual_ui, cid) =
            match ws_cmd {
                workbench_proto::ClientCommand::SendPrompt {
                    session_id,
                    worker_id,
                    text,
                    media_ids,
                    local_media,
                    delivery,
                    visual_ui,
                    client_message_id,
                } => (
                    session_id,
                    worker_id,
                    text,
                    media_ids,
                    local_media,
                    delivery,
                    visual_ui,
                    client_message_id,
                ),
                other => panic!("unexpected cmd: {other:?}"),
            };
        let first = engine
            .submit_prompt_tracked_with_refs(
                workbench_host::PromptSubmission {
                    session_id: session_id.clone(),
                    worker_id: worker_id.clone(),
                    text: text.clone(),
                    media_ids: media_ids.clone(),
                    local_media: local_media.clone(),
                    delivery,
                    message_id: cid.clone(),
                    visual_ui,
                },
                workbench_proto::PromptOrigin::Human,
                Vec::new(),
                true,
            )
            .expect("first hot-ws submit");
        assert!(!first.deduplicated);
        assert_eq!(first.message_id, "cm_hotws_fallback_01");

        // 2. Timed-out WS falls back to HTTP `/send` reusing the exact same `client_message_id`
        let fallback = engine
            .submit_prompt_tracked_with_refs(
                workbench_host::PromptSubmission {
                    session_id: session_id.clone(),
                    worker_id,
                    text,
                    media_ids,
                    local_media,
                    delivery,
                    message_id: cid,
                    visual_ui,
                },
                workbench_proto::PromptOrigin::Human,
                Vec::new(),
                true,
            )
            .expect("idempotent http fallback");
        assert!(fallback.deduplicated, "HTTP fallback must deduplicate against prior WS send");
        assert_eq!(fallback.message_id, "cm_hotws_fallback_01");

        let final_snap = engine
            .get_session_snapshot_no_focus(&sid, workbench_proto::SnapshotOptions::default())
            .expect("session snapshot");
        let user_msgs = final_snap
            .timeline
            .items
            .iter()
            .filter(|it| matches!(it.kind, workbench_proto::TimelineItemKind::UserMessage { .. }))
            .count();
        assert_eq!(user_msgs, 1, "Must record exactly 1 UserMessage despite WS + HTTP fallback");

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compute_supervisor_sleep_ms_clamps_for_sub_100ms_timer_precision() {
        use super::bots::{
            SUPERVISOR_MAX_SLEEP_MS, SUPERVISOR_MIN_SLEEP_MS, compute_supervisor_sleep_ms,
        };
        assert_eq!(compute_supervisor_sleep_ms(1_000_000, None), SUPERVISOR_MAX_SLEEP_MS);
        assert_eq!(
            compute_supervisor_sleep_ms(1_000_000, Some(1_010)),
            SUPERVISOR_MAX_SLEEP_MS
        );
        assert_eq!(compute_supervisor_sleep_ms(1_000_150, Some(1_001)), 850);
        assert_eq!(
            compute_supervisor_sleep_ms(1_000_995, Some(1_001)),
            SUPERVISOR_MIN_SLEEP_MS
        );
        assert_eq!(compute_supervisor_sleep_ms(1_001_000, Some(1_001)), 0);
        assert_eq!(compute_supervisor_sleep_ms(1_005_000, Some(1_001)), 0);
    }

    #[tokio::test]
    async fn deterministic_bot_timers_and_bot_say_triggers_deliver_zero_llm_even_when_busy() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        use workbench_core::bots::{
            BotEnvelope, BotGoal, BotGoalPatch, BotGoalStatus, BotSpec, BotStore, BotTimerAction,
        };
        use workbench_host::EngineConfig;
        use workbench_proto::{ApprovalPolicy, SnapshotOptions, TimelineItemKind, TimelineView};

        let uniq = format!(
            "det-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        );
        let tmp = std::env::temp_dir().join(format!("anix-det-say-{uniq}"));
        let bots_dir = tmp.join("bots");
        let work_dir = tmp.join("workspace");
        let trig_cfg = tmp.join("triggers.toml");
        std::fs::create_dir_all(&bots_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        // A worker script that sleeps 30s so the Bot's session stays genuinely `busy`!
        let busy_anix = tmp.join("busy-anix.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &busy_anix,
                "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 30\n",
            )
            .unwrap();
            let mut perms = std::fs::metadata(&busy_anix).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&busy_anix, perms).unwrap();
        }

        let card_file = work_dir.join("briefing.md");
        std::fs::write(&card_file, "  # Morning Card\n  - Item A\n").unwrap();

        let engine = WorkbenchEngine::start(EngineConfig {
            cwd: work_dir.clone(),
            anix_bin: Some(busy_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Auto),
        })
        .expect("start engine");

        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };

        let store = BotStore::open(bots_dir.clone());
        let mut bot = BotSpec::new(&uniq, "Deterministic Bot").unwrap();
        bot.binding.cwd = Some(work_dir.clone());
        let created_sess = engine
            .create_session(workbench_proto::CreateSessionRequest {
                title: Some("Det Bot Session".into()),
                cwd: Some(work_dir.to_string_lossy().into_owned()),
                policy: Some(ApprovalPolicy::Auto),
                ..Default::default()
            })
            .expect("create bot session");
        bot.session_id = Some(created_sess.session_id.clone());
        store.save(&bot).unwrap();

        // Start a long-running turn so `session_live_state.1 == true` (`busy`).
        let _ = engine.submit_prompt(
            workbench_host::PromptSubmission {
                session_id: created_sess.session_id.clone(),
                worker_id: None,
                text: "keep busy".into(),
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: workbench_proto::PromptDelivery::Queue,
                message_id: None,
                visual_ui: Some(false),
            },
            workbench_proto::PromptOrigin::Human,
        );

        let g_open = store
            .create_goal(&uniq, BotGoal::new("Active rollout").unwrap())
            .unwrap();
        let g_done = store
            .create_goal(&uniq, BotGoal::new("Already finished").unwrap())
            .unwrap();
        let _ = store.update_goal(
            &uniq,
            &g_done.id,
            BotGoalPatch {
                status: Some(BotGoalStatus::Done),
                ..Default::default()
            },
        );

        // 1. Deterministic `Say` with open goal + `also_wake_prompt`: delivers immediately while busy
        //    AND enqueues a background `Wake` envelope.
        let mut env_say = BotEnvelope::new(
            uniq.clone(),
            workbench_core::bots::BotEventKind::Timer,
            workbench_core::bots::BotEventTrust::Owner,
            "bot:schedule",
            "On-time alert!",
        );
        env_say.action = BotTimerAction::Say {
            text: "On-time alert!".into(),
            title: Some("Timer Alert".into()),
            level: Some("interrupt".into()),
            goal_id: Some(g_open.id.clone()),
            silent: false,
            if_goal_open: Some(g_open.id.clone()),
            also_wake_prompt: Some("Follow up asynchronously".into()),
        };
        let out_say =
            super::bots::execute_deterministic_bot_timer(&state, &store, &bot, &env_say)
                .expect("execute Say timer");
        assert!(matches!(
            out_say,
            super::bots::DeterministicTimerOutcome::Delivered {
                also_woke: true,
                ..
            }
        ));
        assert_eq!(
            store.pending_inbox_count(&uniq),
            1,
            "also_wake_prompt must enqueue follow-up Wake envelope"
        );

        // 2. Deterministic `Say` gated on closed goal: skipped cleanly (no extra message or wake).
        let mut env_closed = BotEnvelope::new(
            uniq.clone(),
            workbench_core::bots::BotEventKind::Timer,
            workbench_core::bots::BotEventTrust::Owner,
            "bot:schedule",
            "Should skip",
        );
        env_closed.action = BotTimerAction::Say {
            text: "Should skip".into(),
            title: None,
            level: Some("ambient".into()),
            goal_id: None,
            silent: true,
            if_goal_open: Some(g_done.id.clone()),
            also_wake_prompt: Some("Should not wake".into()),
        };
        let out_closed =
            super::bots::execute_deterministic_bot_timer(&state, &store, &bot, &env_closed)
                .expect("execute closed-goal timer");
        assert!(matches!(
            out_closed,
            super::bots::DeterministicTimerOutcome::SkippedGoalClosed { .. }
        ));
        assert_eq!(store.pending_inbox_count(&uniq), 1);

        // 3. Deterministic `SayFile` resolves relative path against `bot.binding.cwd` and preserves
        //    leading Markdown indentation; missing file skips cleanly without panicking.
        let mut env_file = BotEnvelope::new(
            uniq.clone(),
            workbench_core::bots::BotEventKind::Timer,
            workbench_core::bots::BotEventTrust::Owner,
            "bot:schedule",
            "[say-file] briefing.md",
        );
        env_file.action = BotTimerAction::SayFile {
            path: "briefing.md".into(),
            title: Some("Brief".into()),
            level: Some("ambient".into()),
            goal_id: None,
            silent: true,
            if_goal_open: None,
            also_wake_prompt: None,
        };
        let out_file =
            super::bots::execute_deterministic_bot_timer(&state, &store, &bot, &env_file)
                .expect("execute SayFile timer");
        assert!(matches!(
            out_file,
            super::bots::DeterministicTimerOutcome::Delivered {
                also_woke: false,
                ..
            }
        ));

        let mut env_missing = env_file.clone();
        env_missing.action = BotTimerAction::SayFile {
            path: "does-not-exist.md".into(),
            title: None,
            level: None,
            goal_id: None,
            silent: true,
            if_goal_open: None,
            also_wake_prompt: None,
        };
        let out_missing =
            super::bots::execute_deterministic_bot_timer(&state, &store, &bot, &env_missing)
                .expect("missing file skips gracefully");
        assert!(matches!(
            out_missing,
            super::bots::DeterministicTimerOutcome::SkippedInvalidContent { .. }
        ));

        // Verify both delivered messages entered `messages.jsonl`, `unread_count == 2`, AND `timeline.jsonl` (`bot_pure`)!
        let summary = store.message_summary(&uniq);
        assert_eq!(summary.unread_count, 2);
        let pure_snap = engine
            .get_session_snapshot_no_focus(
                &created_sess.session_id,
                SnapshotOptions {
                    view: TimelineView::BotPure,
                    ..Default::default()
                },
            )
            .expect("bot_pure snapshot");
        let bot_say_texts: Vec<String> = pure_snap
            .timeline
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::BotSay { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            bot_say_texts,
            vec!["On-time alert!", "  # Morning Card\n  - Item A"]
        );

        // 4. Unified `TriggerTarget::BotSay` via HTTP (`PUT /api/triggers`, `POST .../run`,
        //    `POST /api/hooks/{slug}`) + `POST /api/bots/{id}/timers`!
        let prev_bots_env = std::env::var_os("ANIX_BOTS_DIR");
        let prev_trig_env = std::env::var_os("ANIX_TRIGGERS_CONFIG");
        unsafe {
            std::env::set_var("ANIX_BOTS_DIR", &bots_dir);
            std::env::set_var("ANIX_TRIGGERS_CONFIG", &trig_cfg);
        }

        let app = build_router(state.clone());

        // 4a. `POST /api/bots/{id}/timers` creates a `Say` timer cleanly
        let timer_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/bots/{uniq}/timers"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "delay_secs": 300,
                            "action": {
                                "kind": "say",
                                "text": "Scheduled HTTP say",
                                "level": "ambient",
                                "silent": true
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(timer_resp.status(), axum::http::StatusCode::CREATED);

        // 4b. `PUT /api/triggers/det-hook` targeting `bot_say` with webhook + `if_goal_open`
        let put_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/triggers/det-hook")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "target_kind": "bot_say",
                            "bot_id": uniq,
                            "text": "Webhook direct say!",
                            "title": "Hook",
                            "level": "ambient",
                            "silent": true,
                            "if_goal_open": g_open.id,
                            "webhook_slug": "det-say-hook"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_resp.status(), axum::http::StatusCode::OK);
        let put_bytes = axum::body::to_bytes(put_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let put_json: serde_json::Value = serde_json::from_slice(&put_bytes).unwrap();
        let secret = put_json["webhook_secret"].as_str().expect("webhook_secret").to_owned();
        assert_eq!(put_json["trigger"]["target_kind"], "bot_say");

        // 4c. Fire via webhook `POST /api/hooks/det-say-hook` -> delivers immediately via `deliver_bot_say_internal`!
        let hook_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/hooks/det-say-hook")
                    .header("x-anix-webhook-secret", secret.as_str())
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hook_resp.status(), axum::http::StatusCode::OK);
        let hook_bytes = axum::body::to_bytes(hook_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let hook_json: serde_json::Value = serde_json::from_slice(&hook_bytes).unwrap();
        assert_eq!(hook_json["target_kind"], "bot_say");
        assert_eq!(hook_json["delivered"], true);

        // 4d. Close `g_open` and re-fire via manual run -> skipped (`goal_closed`)!
        let _ = store.update_goal(
            &uniq,
            &g_open.id,
            BotGoalPatch {
                status: Some(BotGoalStatus::Done),
                ..Default::default()
            },
        );
        let run_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/triggers/det-hook/run")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(run_resp.status(), axum::http::StatusCode::OK);
        let run_bytes = axum::body::to_bytes(run_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let run_json: serde_json::Value = serde_json::from_slice(&run_bytes).unwrap();
        assert_eq!(run_json["delivered"], false);
        assert!(
            run_json["skipped_reason"]
                .as_str()
                .unwrap_or("")
                .starts_with("goal_closed:")
        );

        // Confirm total delivered BotSay count on timeline is 3 (Say + SayFile + Webhook BotSay).
        let pure_after = engine
            .get_session_snapshot_no_focus(
                &created_sess.session_id,
                SnapshotOptions {
                    view: TimelineView::BotPure,
                    ..Default::default()
                },
            )
            .expect("bot_pure after webhook");
        let bot_say_after: Vec<String> = pure_after
            .timeline
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::BotSay { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            bot_say_after,
            vec![
                "On-time alert!",
                "  # Morning Card\n  - Item A",
                "Webhook direct say!"
            ]
        );

        unsafe {
            match prev_bots_env {
                Some(v) => std::env::set_var("ANIX_BOTS_DIR", v),
                None => std::env::remove_var("ANIX_BOTS_DIR"),
            }
            match prev_trig_env {
                Some(v) => std::env::set_var("ANIX_TRIGGERS_CONFIG", v),
                None => std::env::remove_var("ANIX_TRIGGERS_CONFIG"),
            }
        }
        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn watch_cmd_shell_probe_and_cross_rollover_delegate_wakeup_routing_work_end_to_end() {
        use workbench_core::bots::{
            BotGoal, BotSpec, BotStore, GoalWakeContract, WatchCmdOutcome, WatchTrigger,
        };
        use workbench_host::EngineConfig;
        use workbench_proto::{ApprovalPolicy, SnapshotOptions, TimelineItemKind};

        static V2_BOT_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _env_guard = V2_BOT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!(
            "anix-v2-watch-delegate-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bots_dir = tmp.join("bots");
        let work_dir = tmp.join("work");
        std::fs::create_dir_all(&bots_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        let dummy_anix = tmp.join("dummy-anix.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &dummy_anix,
                "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 2\n",
            )
            .unwrap();
            let mut perms = std::fs::metadata(&dummy_anix).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&dummy_anix, perms).unwrap();
        }

        let prev_bots_env = std::env::var_os("ANIX_BOTS_DIR");
        unsafe { std::env::set_var("ANIX_BOTS_DIR", &bots_dir) };

        let engine = WorkbenchEngine::start(EngineConfig {
            cwd: work_dir.clone(),
            anix_bin: Some(dummy_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Auto),
        })
        .expect("start engine");
        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let store = BotStore::open(bots_dir.clone());

        let mut bot = BotSpec::new("devbot", "Dev Bot").unwrap();
        bot.binding.cwd = Some(work_dir.clone());
        store.save(&bot).unwrap();

        // 1. Real shell WatchCmd probe: fails first -> 0-LLM SilentPoll, then sentinel file appears -> Triggered!
        let sentinel = work_dir.join("build.ready");
        let now = workbench_proto::now_unix_secs();
        let mut goal = BotGoal::new("Wait for build sentinel").unwrap();
        goal.wake_contract = GoalWakeContract::WatchCmd {
            cmd: format!("test -f '{}'", sentinel.display()),
            cwd: Some(work_dir.display().to_string()),
            interval_secs: 30,
            timeout_at_unix: now + 3600,
            last_checked_unix: 0,
            last_exit_code: None,
            last_output_hash: None,
            trigger: WatchTrigger::ExitZero,
        };
        let saved_goal = store.create_goal("devbot", goal).unwrap();

        let (code1, tail1, to1) =
            super::bots::execute_watch_cmd_probe(&format!("test -f '{}'", sentinel.display()), None)
                .await;
        assert_ne!(code1, Some(0));
        assert!(!to1);
        let out1 = store
            .record_watch_cmd_outcome("devbot", &saved_goal.id, now, code1, &tail1, to1)
            .unwrap();
        assert_eq!(out1, WatchCmdOutcome::SilentPoll);
        assert_eq!(store.pending_inbox_count("devbot"), 0);

        std::fs::write(&sentinel, "ok").unwrap();
        let (code2, tail2, to2) =
            super::bots::execute_watch_cmd_probe(&format!("test -f '{}'", sentinel.display()), None)
                .await;
        assert_eq!(code2, Some(0));
        let out2 = store
            .record_watch_cmd_outcome("devbot", &saved_goal.id, now + 30, code2, &tail2, to2)
            .unwrap();
        assert!(matches!(out2, WatchCmdOutcome::Triggered { .. }));
        assert_eq!(store.pending_inbox_count("devbot"), 1);
        let _ = store.claim_next_event("devbot");

        // 2. Cross-rollover `delegate` routing:
        //    Create Bot session `s1`, roll over to `s2`, and deliver a subagent completion wakeup
        //    whose `parent_session_id` was the RETIRED `s1` (with `goal_id = saved_goal.id`).
        let s1 = engine
            .create_session(workbench_proto::CreateSessionRequest {
                cwd: Some(work_dir.display().to_string()),
                source: Some("bot:devbot".to_owned()),
                title: Some("Dev Bot s1".to_owned()),
                background: true,
                ..Default::default()
            })
            .unwrap();
        let s2 = engine
            .create_session(workbench_proto::CreateSessionRequest {
                cwd: Some(work_dir.display().to_string()),
                source: Some("bot:devbot".to_owned()),
                title: Some("Dev Bot s2".to_owned()),
                background: true,
                ..Default::default()
            })
            .unwrap();
        let mut updated_bot = store.load("devbot").unwrap();
        updated_bot.previous_session_ids.push(s1.session_id.clone());
        updated_bot.session_id = Some(s2.session_id.clone());
        store.save(&updated_bot).unwrap();

        let child_snap = serde_json::json!({
            "id": "s-child99",
            "title": "Build worker",
            "status": "done",
            "turns": 2,
            "goal_id": saved_goal.id,
            "parent_bot_id": "devbot",
            "summary": "All crates compiled cleanly."
        });
        let wakeup_msg =
            super::wakeup::format_parent_completion_wakeup("s-child99", &child_snap);
        assert!(wakeup_msg.contains(&format!("- goal_id: {}", saved_goal.id)));

        // Deliver wakeup referencing the RETIRED `s1.session_id` — must auto-route to `s2` via `bot:devbot`!
        let _ = super::wakeup::deliver_local_parent_wakeup(
            state.clone(),
            s1.session_id.clone(),
            Some("devbot".to_owned()),
            workbench_proto::PromptOrigin::Subagent {
                node_id: None,
                session_id: "s-child99".to_owned(),
                event: workbench_proto::SubagentEvent::Completed,
            },
            wakeup_msg,
        )
        .await;

        let s1_snap = engine
            .get_session_snapshot_no_focus(&s1.session_id, SnapshotOptions::default())
            .unwrap();
        let s2_snap = engine
            .get_session_snapshot_no_focus(&s2.session_id, SnapshotOptions::default())
            .unwrap();
        assert!(
            s1_snap.timeline.items.is_empty(),
            "retired Bot session s1 must NOT receive post-rollover delegate wakeup"
        );
        assert!(
            s2_snap.timeline.items.iter().any(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, .. } => {
                    text.contains("All crates compiled cleanly.")
                        && text.contains(&saved_goal.id)
                }
                _ => false,
            }),
            "active post-rollover Bot session s2 must receive delegate wakeup with goal_id"
        );

        unsafe {
            match prev_bots_env {
                Some(v) => std::env::set_var("ANIX_BOTS_DIR", v),
                None => std::env::remove_var("ANIX_BOTS_DIR"),
            }
        }
        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn bot_dream_light_deep_rollover_preemption_and_admin_authz() {
        use std::future::Future;
        use std::pin::Pin;
        use workbench_core::bot_dream::{
            BotDreamMode, load_dream_state,
        };
        use workbench_core::bot_memory::read_dag_nodes;
        use workbench_core::bots::{BotMessage, BotMessageKind, BotSpec, BotStore};
        use workbench_host::EngineConfig;
        use workbench_proto::ApprovalPolicy;
        use super::bot_dream_runner::{
            DreamBotRequest, DreamCancelToken, DreamExecError, DreamRunOptions, DreamerExecutor,
            dream_bot_in_store, get_bot_dream_status_in_store, preempt_bot_dream,
            run_bot_dream_with_executor,
        };

        struct MockDreamExecutor {
            reply: Result<String, DreamExecError>,
            wait_for_cancel: bool,
            started_notify: Option<Arc<tokio::sync::Notify>>,
        }

        impl DreamerExecutor for MockDreamExecutor {
            fn execute<'a>(
                &'a self,
                _state: &'a AppState,
                _bot: &'a BotSpec,
                _prompt: &'a str,
                cancel: &'a DreamCancelToken,
                _dreamer_sid_slot: &'a Arc<StdMutex<Option<String>>>,
            ) -> Pin<Box<dyn Future<Output = Result<String, DreamExecError>> + Send + 'a>> {
                Box::pin(async move {
                    if let Some(ref n) = self.started_notify {
                        n.notify_one();
                    }
                    if self.wait_for_cancel {
                        cancel.cancelled().await;
                        return Err(DreamExecError::Cancelled);
                    }
                    self.reply.clone()
                })
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "anix-dream-e2e-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let work_dir = tmp.join("work");
        let bots_dir = tmp.join("bots");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&bots_dir).unwrap();
        let dummy_anix = tmp.join("dummy-anix");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &dummy_anix,
                "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then echo '{\"providers\":[]}'; exit 0; fi\nsleep 2\n",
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
            cwd: work_dir.clone(),
            anix_bin: Some(dummy_anix),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Auto),
        })
        .expect("start engine");

        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::new(HiveFsUploadRegistry::new()),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let store = BotStore::open(bots_dir.clone());

        let s1 = engine
            .create_session(workbench_proto::CreateSessionRequest {
                cwd: Some(work_dir.display().to_string()),
                source: Some("bot:dreambot".to_owned()),
                title: Some("[bot] Dream Bot".to_owned()),
                background: true,
                muted_in_sidebar: true,
                model: None,
                provider: None,
                effort: None,
                acp_profile: None,
                acp_resume_session: None,
                policy: Some(ApprovalPolicy::Auto),
                acp_mode: None,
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
            })
            .expect("create initial bot session");

        let mut bot = BotSpec::new("dreambot", "Dream Bot").unwrap();
        bot.binding.cwd = Some(work_dir.clone());
        bot.session_id = Some(s1.session_id.clone());
        store.save(&bot).unwrap();
        store
            .write_memory(
                "dreambot",
                "# Memory\n<!-- PINNED:START -->\n- Rule A\n<!-- PINNED:END -->\nInitial note.\n",
            )
            .unwrap();
        let mut msg = BotMessage::new("dreambot", BotMessageKind::Proactive, "Completed setup.");
        msg.session_id = Some(s1.session_id.clone());
        store.append_message(&msg).unwrap();

        // 1. Non-admin POST /api/bots/{id}/dream -> 403 Forbidden.
        let non_admin = hive_auth::Principal::User {
            issuer: "https://idp.example".into(),
            subject: "u-viewer".into(),
            email: Some("viewer@example.com".into()),
            display_name: "Viewer".into(),
            roles: vec!["viewer".into()],
            org: None,
            trust_domain: "external".into(),
            provider: "oidc".into(),
        };
        let noop_exec: Arc<dyn DreamerExecutor> = Arc::new(MockDreamExecutor {
            reply: Ok("{}".into()),
            wait_for_cancel: false,
            started_notify: None,
        });
        let resp_403 = dream_bot_in_store(
            state.clone(),
            store.clone(),
            non_admin,
            "dreambot".into(),
            DreamBotRequest {
                mode: Some("light".into()),
                dry_run: Some(true),
                rollover: None,
                force: None,
            },
            Arc::clone(&noop_exec),
        )
        .await;
        assert_eq!(resp_403.status(), StatusCode::FORBIDDEN);

        // 2. Admin dry_run -> 200 OK with 0-LLM signal bundle.
        let resp_dry = dream_bot_in_store(
            state.clone(),
            store.clone(),
            hive_auth::Principal::LocalOwner,
            "dreambot".into(),
            DreamBotRequest {
                mode: Some("auto".into()),
                dry_run: Some(true),
                rollover: None,
                force: None,
            },
            Arc::clone(&noop_exec),
        )
        .await;
        assert_eq!(resp_dry.status(), StatusCode::OK);
        let dry_bytes = axum::body::to_bytes(resp_dry.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let dry_json: serde_json::Value = serde_json::from_slice(&dry_bytes).unwrap();
        assert_eq!(dry_json["status"], "dry_run");
        assert_eq!(dry_json["signal"]["new_bot_messages"], 1);

        // 3. Light Dream end-to-end with Mock Dreamer: commits MEMORY.md, topic file, snapshot & state.
        let light_json = serde_json::json!({
            "summary": "Consolidated setup notes into topic file",
            "memory_md": "# Memory\n<!-- PINNED:START -->\n- Rule A\n<!-- PINNED:END -->\n- See `memory/setup.md`.\n",
            "memory_topics": [{"filename": "setup.md", "content": "# Setup\nCompleted setup cleanly.\n", "delete": false}],
            "handoff_md": null,
            "goal_updates": []
        })
        .to_string();
        let light_exec: Arc<dyn DreamerExecutor> = Arc::new(MockDreamExecutor {
            reply: Ok(light_json.clone()),
            wait_for_cancel: false,
            started_notify: None,
        });
        let light_out = run_bot_dream_with_executor(
            state.clone(),
            store.clone(),
            "dreambot".into(),
            DreamRunOptions {
                requested_mode: Some(BotDreamMode::Light),
                dry_run: false,
                auto_rollover: false,
                force: false,
            },
            light_exec,
        )
        .await
        .expect("light dream ok");
        assert!(light_out.ok);
        assert_eq!(light_out.status, "applied");
        assert!(light_out.report.as_ref().unwrap().applied_memory_md);
        assert_eq!(
            light_out.report.as_ref().unwrap().written_topics,
            vec!["setup.md"]
        );
        assert!(store.memory_topics_dir("dreambot").join("setup.md").is_file());
        let st_after_light = load_dream_state(&store, "dreambot");
        assert_eq!(
            st_after_light.last_summary.as_deref(),
            Some("Consolidated setup notes into topic file")
        );
        assert_eq!(st_after_light.consecutive_failures, 0);

        // 4. Deep Dream WITHOUT handoff_md -> aborts rollover & sets exponential backoff.
        let bad_deep_exec: Arc<dyn DreamerExecutor> = Arc::new(MockDreamExecutor {
            reply: Ok(serde_json::json!({
                "summary": "Missing handoff",
                "memory_md": null,
                "memory_topics": [],
                "handoff_md": null,
                "goal_updates": []
            })
            .to_string()),
            wait_for_cancel: false,
            started_notify: None,
        });
        let bad_deep = run_bot_dream_with_executor(
            state.clone(),
            store.clone(),
            "dreambot".into(),
            DreamRunOptions {
                requested_mode: Some(BotDreamMode::Deep),
                dry_run: false,
                auto_rollover: true,
                force: true,
            },
            bad_deep_exec,
        )
        .await
        .expect("deep failure returns structured outcome");
        assert!(!bad_deep.ok);
        assert_eq!(bad_deep.status, "failed");
        assert!(bad_deep.rollover.is_none());
        assert_eq!(
            store.load("dreambot").unwrap().session_id.as_deref(),
            Some(s1.session_id.as_str())
        );
        let st_after_fail = load_dream_state(&store, "dreambot");
        assert_eq!(st_after_fail.consecutive_failures, 1);
        assert!(st_after_fail.backoff_until_unix > workbench_proto::now_unix_secs());

        // 5. Deep Dream WITH handoff_md -> writes HANDOFF.md, rolls over to fresh session & writes dag.jsonl!
        let deep_exec: Arc<dyn DreamerExecutor> = Arc::new(MockDreamExecutor {
            reply: Ok(serde_json::json!({
                "summary": "Completed Phase 1 and prepared clean handoff",
                "memory_md": null,
                "memory_topics": [],
                "handoff_md": "## Next Shift\n- Continue Phase 2 verification.\n",
                "goal_updates": []
            })
            .to_string()),
            wait_for_cancel: false,
            started_notify: None,
        });
        let deep_out = run_bot_dream_with_executor(
            state.clone(),
            store.clone(),
            "dreambot".into(),
            DreamRunOptions {
                requested_mode: Some(BotDreamMode::Deep),
                dry_run: false,
                auto_rollover: true,
                force: true,
            },
            deep_exec,
        )
        .await
        .expect("deep dream ok");
        assert!(deep_out.ok);
        assert_eq!(deep_out.status, "rolled_over");
        let roll = deep_out.rollover.as_ref().expect("rollover outcome");
        assert_eq!(roll.previous_session_id.as_deref(), Some(s1.session_id.as_str()));
        assert_ne!(roll.session_id, s1.session_id);
        assert!(store.read_handoff("dreambot").contains("Continue Phase 2 verification"));
        let dag_nodes = read_dag_nodes(&store, "dreambot");
        assert!(
            dag_nodes.iter().any(|n| n.session_id.as_deref() == Some(s1.session_id.as_str())
                && n.summary.contains("Completed Phase 1 and prepared clean handoff")),
            "expected retired session dag node with Dreamer summary, got {dag_nodes:?}"
        );
        let st_after_deep = load_dream_state(&store, "dreambot");
        assert_eq!(st_after_deep.consecutive_failures, 0);
        assert!(st_after_deep.last_rollover_at_unix > 0);
        assert_eq!(
            st_after_deep.last_dream_session_id.as_deref(),
            Some(roll.session_id.as_str())
        );

        // 6. Human preemption cancels in-flight Dreamer in 0ms without writing disk or bumping failures.
        let started = Arc::new(tokio::sync::Notify::new());
        let slow_exec: Arc<dyn DreamerExecutor> = Arc::new(MockDreamExecutor {
            reply: Ok(light_json),
            wait_for_cancel: true,
            started_notify: Some(Arc::clone(&started)),
        });
        let st_clone = state.clone();
        let store_clone = store.clone();
        let mem_before_preempt = store.read_memory("dreambot");
        let handle = tokio::spawn(async move {
            run_bot_dream_with_executor(
                st_clone,
                store_clone,
                "dreambot".into(),
                DreamRunOptions {
                    requested_mode: Some(BotDreamMode::Light),
                    dry_run: false,
                    auto_rollover: false,
                    force: true,
                },
                slow_exec,
            )
            .await
        });
        started.notified().await;
        preempt_bot_dream(&state, "dreambot");
        let preempt_out = handle.await.unwrap().expect("preempted cleanly");
        assert!(preempt_out.ok);
        assert_eq!(preempt_out.status, "preempted");
        assert_eq!(store.read_memory("dreambot"), mem_before_preempt);
        assert_eq!(load_dream_state(&store, "dreambot").consecutive_failures, 0);

        // 7. GET /api/bots/{id}/dream-status returns dream_state, policy, metrics, running=false.
        let st_resp = get_bot_dream_status_in_store(
            &state,
            &store,
            &hive_auth::Principal::LocalOwner,
            "dreambot",
        );
        assert_eq!(st_resp.status(), StatusCode::OK);
        let st_bytes = axum::body::to_bytes(st_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let st_json: serde_json::Value = serde_json::from_slice(&st_bytes).unwrap();
        assert_eq!(st_json["running"], false);
        assert_eq!(st_json["policy"]["rollover_token_threshold"], 380_000);
        assert_eq!(
            st_json["dream_state"]["last_summary"],
            "Completed Phase 1 and prepared clean handoff"
        );

        // 8. Regression (Fix 2): IdleCompact failure writes exponential backoff & deduplicates
        //    concurrent triggers while `in_flight_compacts` holds the bot.
        {
            let mut g = state.in_flight_compacts.lock().unwrap();
            g.insert("dreambot".into());
        }
        let dup_skipped = super::bot_dream_runner::run_idle_compact_for_bot(
            state.clone(),
            store.clone(),
            "dreambot".into(),
            roll.session_id.clone(),
            Some(250_000),
        )
        .await;
        assert!(
            !dup_skipped,
            "duplicate concurrent idle /compact must be skipped while in_flight_compacts holds bot"
        );
        state.in_flight_compacts.lock().unwrap().remove("dreambot");

        // Trigger idle /compact against unmaterialized/missing WAL session -> fails cleanly AND
        // writes exponential backoff so evaluate_bot_dream_decision will NOT retry every 60s!
        let fail_ok = super::bot_dream_runner::run_idle_compact_for_bot(
            state.clone(),
            store.clone(),
            "dreambot".into(),
            roll.session_id.clone(),
            Some(250_000),
        )
        .await;
        assert!(!fail_ok);
        let st_compact_fail = load_dream_state(&store, "dreambot");
        assert_eq!(st_compact_fail.consecutive_failures, 1);
        let now_check = workbench_proto::now_unix_secs();
        assert!(st_compact_fail.backoff_until_unix > now_check);
        assert!(
            st_compact_fail
                .last_error
                .as_deref()
                .unwrap_or("")
                .contains("auto /compact failed")
        );
        assert_eq!(
            workbench_core::bot_dream::evaluate_bot_dream_decision(
                &bot.dream,
                &st_compact_fail,
                &workbench_core::bot_dream::DreamIdleMetrics {
                    bot_enabled: true,
                    supports_compact: true,
                    session_id: Some(roll.session_id.clone()),
                    last_context_tokens: Some(250_000),
                    turn_count: 10,
                    idle_secs: 1800,
                    ..Default::default()
                },
                now_check
            ),
            workbench_core::bot_dream::BotDreamDecision::None
        );

        // 9. Regression (Fix 4b): Dreamer inherits {acp_profile, model, provider} from the Bot's
        //    active session meta when `bot.binding` leaves them unset!
        let sdir = engine
            .sessions_dir()
            .join("proj-inherit")
            .join("s-inherit-meta");
        std::fs::create_dir_all(&sdir).unwrap();
        let now_iso = workbench_proto::now_rfc3339();
        let meta = workbench_core::session::SessionMeta {
            id: "s-inherit-meta".into(),
            title: "Inherit Bot".into(),
            cwd: work_dir.clone(),
            created_at: now_iso.clone(),
            updated_at: now_iso,
            agent_path: std::path::PathBuf::from("anix"),
            model: Some("gemini-4-neon".into()),
            provider: Some("acp:agy".into()),
            reasoning_effort: Some("high".into()),
            acp_profile: Some("agy".into()),
            acp_session_id: Some("ext-123".into()),
            acp_mode: None,
            import_source: None,
            external_session_id: None,
            last_context_tokens: Some(120_000),
            last_context_max_tokens: Some(1_000_000),
            last_supports_compact: Some(true),
            reply_seq: 5,
            completion_seq: 5,
            read_seq: 5,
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
            source: Some("bot:inheritbot".into()),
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
        let mut inherit_bot = BotSpec::new("inheritbot", "Inherit Bot").unwrap();
        inherit_bot.session_id = Some("s-inherit-meta".into());
        assert!(inherit_bot.binding.acp_profile.is_none());
        assert!(inherit_bot.binding.model.is_none());
        assert!(inherit_bot.binding.provider.is_none());
        let (prof, mdl, prov) =
            super::bot_dream_runner::resolve_dreamer_session_binding(&engine, &inherit_bot);
        assert_eq!(prof.as_deref(), Some("agy"));
        assert_eq!(mdl.as_deref(), Some("gemini-4-neon"));
        assert_eq!(prov.as_deref(), Some("acp:agy"));

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn hive_fs_upload_registry_ttl_eviction_deletes_abandoned_part_files() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode, header};
        use http_body_util::BodyExt as _;
        use tower::ServiceExt as _;

        let tmp = std::env::temp_dir().join(format!("anix-hive-fs-ttl-{}", uuid::Uuid::new_v4()));
        let cwd = tmp.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        #[cfg(unix)]
        let stub_bin = {
            use std::os::unix::fs::PermissionsExt as _;
            let p = tmp.join("anix-stub");
            std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        #[cfg(windows)]
        let stub_bin = {
            let p = tmp.join("anix-stub.cmd");
            std::fs::write(&p, "@exit /b 0\r\n").unwrap();
            p
        };
        let engine = WorkbenchEngine::start(crate::engine::EngineConfig {
            cwd: cwd.clone(),
            anix_bin: Some(stub_bin),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(workbench_proto::ApprovalPolicy::Auto),
        })
        .expect("start engine");

        let uploads = Arc::new(HiveFsUploadRegistry::new());
        let state = AppState {
            engine: engine.clone(),
            auth_required: false,
            local_ipc: true,
            web_auth: Arc::new(hive_auth::WebAuthManager::open(None)),
            internal_ipc_token: None,
            dev_ui_dir: None,
            hive: None,
            host_cache: Arc::new(tokio::sync::RwLock::new(None)),
            shutdown_notify: None,
            active_waiters: Arc::new(StdMutex::new(HashMap::new())),
            delivered_wakeup_keys: Arc::new(StdMutex::new(HashMap::new())),
            peer_guard: Arc::new(StdMutex::new(PeerMessageGuard::default())),
            plugin_services: Arc::new(PluginServiceManager::new()),
            plugin_caps: Arc::new(crate::plugin_caps::PluginCapabilitySync::new(
                engine.plugins_dir(),
                engine.plugin_permissions_path(),
                engine.peer_store_dir(),
                None,
                None,
            )),
            cluster_events: Arc::new(ClusterEventHub::new()),
            hive_stream: Arc::new(HiveStreamHub::new()),
            hive_fs_uploads: Arc::clone(&uploads),
            in_flight_dreams: Arc::new(StdMutex::new(HashMap::new())),
            in_flight_compacts: Arc::new(StdMutex::new(HashSet::new())),
            dream_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let app = build_router(state);

        // Start one upload and leave it abandoned.
        let stale_dst = cwd.join("stale.bin");
        let resp1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/hive/fs/upload/init")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "path": stale_dst.display().to_string() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let j1: serde_json::Value =
            serde_json::from_slice(&resp1.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let stale_id = j1["upload_id"].as_str().unwrap().to_owned();
        let stale_part = cwd.join(format!(".anix-cp-{stale_id}.part"));
        assert!(stale_part.is_file());
        assert_eq!(uploads.active_count(), 1);

        // Backdate last_activity past the 15-minute TTL, then trigger another init -> must reap stale `.part`.
        uploads.backdate_last_activity(
            &stale_id,
            super::hive_fs::HIVE_FS_UPLOAD_TTL + Duration::from_secs(5),
        );
        let fresh_dst = cwd.join("fresh.bin");
        let resp2 = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/hive/fs/upload/init")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "path": fresh_dst.display().to_string() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let j2: serde_json::Value =
            serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let fresh_id = j2["upload_id"].as_str().unwrap().to_owned();
        let fresh_part = cwd.join(format!(".anix-cp-{fresh_id}.part"));

        assert!(
            !stale_part.exists(),
            "expired upload .part file must be automatically deleted on subsequent init"
        );
        assert!(fresh_part.is_file());
        assert_eq!(
            uploads.active_count(),
            1,
            "only the fresh upload should remain registered"
        );

        // Dropping registry cleans remaining active `.part`.
        drop(uploads);
        assert!(!fresh_part.exists());

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
