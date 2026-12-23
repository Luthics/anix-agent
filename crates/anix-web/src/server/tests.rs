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

        let q4: Query<FleetLatestQuery> =
            Query::try_from_uri(&"/api/fleet/latest?refresh=1".parse::<Uri>().unwrap())
                .expect("refresh=1 must parse");
        assert_eq!(q4.0.refresh, Some(true));

        let q5: Query<FleetMatrixQuery> =
            Query::try_from_uri(&"/api/fleet/matrix?refresh_latest=1".parse::<Uri>().unwrap())
                .expect("refresh_latest=1 must parse");
        assert_eq!(q5.0.refresh_latest, Some(true));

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
            &[],
        );
        assert!(prompt.contains("parent_session: luthicszhao-mb3:s-parent"));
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
        let apr_msg = format_parent_approval_wakeup("luthics-yii:s-child", "Phase 1", &apr);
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
            engine,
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
            cluster_events: Arc::new(ClusterEventHub::new()),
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
}
