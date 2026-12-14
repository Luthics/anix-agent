use super::*;

// ─────────────────────────────── Fleet Version Matrix & Push Upgrade APIs ───────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub(super) struct FleetLatestQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) refresh: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct FleetMatrixQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) refresh_latest: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct FleetNodeInfo {
    ok: bool,
    node_id: String,
    version: String,
    target: String,
    os: String,
    arch: String,
    install_prefix: String,
    config_applied_rev: u64,
    cluster_baseline_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_from_node: Option<String>,
    auto_sync_anix: bool,
    auto_sync_providers: bool,
    auto_sync_agent: bool,
    pinned_count: usize,
    uptime_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct FleetMatrixNode {
    node_id: String,
    is_local: bool,
    online: bool,
    fleet_supported: bool,
    scheme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    os: String,
    arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_applied_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cluster_baseline_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_from_node: Option<String>,
    auto_sync_anix: bool,
    auto_sync_providers: bool,
    auto_sync_agent: bool,
    pinned_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uptime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FleetUpgradeChunkRequest {
    upload_id: String,
    filename: String,
    offset: u64,
    total_bytes: u64,
    data_b64: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct FleetUpgradeApplyRequest {
    upload_id: String,
    filename: String,
    sha256: String,
    #[serde(default = "default_true_serde")]
    restart_daemon: bool,
    #[serde(default)]
    restart_web: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct FleetPushUpgradeRequest {
    #[serde(default)]
    tag: Option<String>,
    nodes: Vec<String>,
    #[serde(default = "default_true_serde")]
    restart_daemon: bool,
    #[serde(default)]
    restart_web: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FleetPushNodeResult {
    node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prev_version: Option<String>,
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed_path: Option<String>,
    bytes_pushed: u64,
    duration_ms: u64,
    restart_scheduled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub(super) fn build_local_fleet_info(state: &AppState) -> FleetNodeInfo {
    let paths = node_config_paths(state);
    let sync_st = load_node_sync_state(&paths.sync_state);
    let baseline_rev = load_cluster_baseline(&paths.cluster_baseline)
        .map(|b| b.rev)
        .unwrap_or(0);
    let (node_id, uptime_ms) = if let Some(ref hive) = state.hive {
        let topo = hive.mesh_shared.topology_snapshot();
        (topo.node_id, topo.uptime_ms)
    } else {
        ("local".to_owned(), 0)
    };
    let install_prefix = fleet::resolve_install_prefix()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    FleetNodeInfo {
        ok: true,
        node_id,
        version: workbench_proto::APP_VERSION.to_owned(),
        target: fleet::detect_current_target().to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        install_prefix,
        config_applied_rev: sync_st.applied_cluster_rev,
        cluster_baseline_rev: baseline_rev,
        applied_from_node: sync_st.applied_from_node,
        auto_sync_anix: sync_st.policy.auto_sync_anix,
        auto_sync_providers: sync_st.policy.auto_sync_providers,
        auto_sync_agent: sync_st.policy.auto_sync_agent,
        pinned_count: sync_st.policy.pinned_providers.len() + sync_st.policy.pinned_agents.len(),
        uptime_ms,
    }
}

pub(super) async fn api_fleet_info(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_local_fleet_info(&st)).await {
        Ok(info) => Json(info).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_fleet_latest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FleetLatestQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let refresh = q.refresh.unwrap_or(false);
    let res = tokio::task::spawn_blocking(move || {
        let cached_tags = fleet::list_cached_tags();
        match fleet::resolve_latest_github_tag(fleet::DEFAULT_AGENT_REPO, refresh) {
            Ok(tag) => (Some(tag), cached_tags, None),
            Err(err) => (None, cached_tags, Some(err)),
        }
    })
    .await;

    match res {
        Ok((latest_tag, cached_tags, error)) => Json(serde_json::json!({
            "ok": true,
            "latest_tag": latest_tag,
            "current_version": workbench_proto::APP_VERSION,
            "cached_tags": cached_tags,
            "error": error,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_fleet_matrix(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FleetMatrixQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }

    let refresh_latest = q.refresh_latest.unwrap_or(false);
    let st_local = state.clone();
    let local_bundle = tokio::task::spawn_blocking(move || {
        let local_info = build_local_fleet_info(&st_local);
        let cached_tags = fleet::list_cached_tags();
        let latest_tag = if refresh_latest {
            fleet::resolve_latest_github_tag(fleet::DEFAULT_AGENT_REPO, true).ok()
        } else {
            fleet::cached_latest_github_tag()
        };
        (local_info, cached_tags, latest_tag)
    })
    .await;

    let (local_info, cached_tags, latest_tag) = match local_bundle {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let local_node_id = local_info.node_id.clone();
    let mut max_baseline_rev = local_info.cluster_baseline_rev;

    let mut nodes: Vec<FleetMatrixNode> = vec![FleetMatrixNode {
        node_id: local_info.node_id.clone(),
        is_local: true,
        online: true,
        fleet_supported: true,
        scheme: "local".to_owned(),
        version: Some(local_info.version),
        target: Some(local_info.target),
        os: local_info.os,
        arch: local_info.arch,
        install_prefix: Some(local_info.install_prefix),
        config_applied_rev: Some(local_info.config_applied_rev),
        cluster_baseline_rev: Some(local_info.cluster_baseline_rev),
        applied_from_node: local_info.applied_from_node,
        auto_sync_anix: local_info.auto_sync_anix,
        auto_sync_providers: local_info.auto_sync_providers,
        auto_sync_agent: local_info.auto_sync_agent,
        pinned_count: local_info.pinned_count,
        uptime_ms: Some(local_info.uptime_ms),
        error: None,
    }];

    if let Some(ref hive) = state.hive {
        let topo = hive.mesh_shared.topology_snapshot();
        let workbench_peers: Vec<_> = topo
            .peers
            .into_iter()
            .filter(|p| {
                p.id != local_node_id
                    && (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                    && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
            })
            .collect();

        let hive_cloned = hive.clone();
        let peer_rows: Vec<FleetMatrixNode> = stream::iter(workbench_peers)
            .map(move |peer| {
                let hive_ref = hive_cloned.clone();
                async move {
                    let fallback_os = peer.labels.get("os").cloned().unwrap_or_default();
                    let fallback_arch = peer.labels.get("arch").cloned().unwrap_or_default();
                    let inferred_target =
                        fleet::infer_target_from_os_arch(&fallback_os, &fallback_arch)
                            .map(ToOwned::to_owned);
                    let scheme = peer.scheme.clone();
                    match call_internal_json_on_remote_node(
                        &hive_ref,
                        &peer.id,
                        "GET",
                        "api/fleet/info",
                        b"",
                    )
                    .await
                    {
                        Ok(bytes) => match serde_json::from_slice::<FleetNodeInfo>(&bytes) {
                            Ok(info) => FleetMatrixNode {
                                node_id: peer.id,
                                is_local: false,
                                online: true,
                                fleet_supported: true,
                                scheme,
                                version: Some(info.version),
                                target: Some(info.target),
                                os: info.os,
                                arch: info.arch,
                                install_prefix: Some(info.install_prefix),
                                config_applied_rev: Some(info.config_applied_rev),
                                cluster_baseline_rev: Some(info.cluster_baseline_rev),
                                applied_from_node: info.applied_from_node,
                                auto_sync_anix: info.auto_sync_anix,
                                auto_sync_providers: info.auto_sync_providers,
                                auto_sync_agent: info.auto_sync_agent,
                                pinned_count: info.pinned_count,
                                uptime_ms: Some(info.uptime_ms),
                                error: None,
                            },
                            Err(err) => FleetMatrixNode {
                                node_id: peer.id,
                                is_local: false,
                                online: true,
                                fleet_supported: false,
                                scheme,
                                version: None,
                                target: inferred_target,
                                os: fallback_os,
                                arch: fallback_arch,
                                install_prefix: None,
                                config_applied_rev: None,
                                cluster_baseline_rev: None,
                                applied_from_node: None,
                                auto_sync_anix: false,
                                auto_sync_providers: false,
                                auto_sync_agent: false,
                                pinned_count: 0,
                                uptime_ms: None,
                                error: Some(format!("decode fleet info: {err}")),
                            },
                        },
                        Err(err) => {
                            let is_old_node = err.starts_with("HTTP 404");
                            FleetMatrixNode {
                                node_id: peer.id,
                                is_local: false,
                                online: is_old_node,
                                fleet_supported: false,
                                scheme,
                                version: None,
                                target: inferred_target,
                                os: fallback_os,
                                arch: fallback_arch,
                                install_prefix: None,
                                config_applied_rev: None,
                                cluster_baseline_rev: None,
                                applied_from_node: None,
                                auto_sync_anix: false,
                                auto_sync_providers: false,
                                auto_sync_agent: false,
                                pinned_count: 0,
                                uptime_ms: None,
                                error: Some(if is_old_node {
                                    "pre-fleet version (upgrade once to enable remote push)"
                                        .to_owned()
                                } else {
                                    err
                                }),
                            }
                        }
                    }
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;

        for row in &peer_rows {
            if let Some(rev) = row.cluster_baseline_rev {
                max_baseline_rev = max_baseline_rev.max(rev);
            }
        }
        nodes.extend(peer_rows);
    }

    // Keep local node first, remote peers sorted deterministically by node_id.
    if nodes.len() > 1 {
        nodes[1..].sort_by(|a, b| a.node_id.cmp(&b.node_id));
    }

    Json(serde_json::json!({
        "ok": true,
        "local_node_id": local_node_id,
        "cluster_baseline_rev": max_baseline_rev,
        "latest_tag": latest_tag,
        "cached_tags": cached_tags,
        "nodes": nodes,
    }))
    .into_response()
}

pub(super) async fn api_fleet_upgrade_chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<FleetUpgradeChunkRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let res = tokio::task::spawn_blocking(move || {
        fleet::stage_upload_chunk(
            &req.upload_id,
            &req.filename,
            req.offset,
            req.total_bytes,
            &req.data_b64,
        )
    })
    .await;

    match res {
        Ok(Ok(staged)) => Json(staged).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_fleet_upgrade_apply(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<FleetUpgradeApplyRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let restart_daemon = req.restart_daemon;
    let restart_web = req.restart_web;
    let res = tokio::task::spawn_blocking(move || {
        let applied = fleet::apply_staged_upgrade(
            &req.upload_id,
            &req.filename,
            &req.sha256,
            None,
            restart_daemon,
            restart_web,
        )?;
        let short_sha: String = applied.sha256.chars().take(12).collect();
        append_config_audit(
            &caller,
            "fleet_upgrade",
            &format!(
                "prev={} installed={} sha256={} restart_daemon={} restart_web={}",
                applied.prev_version,
                applied.installed_path,
                short_sha,
                restart_daemon,
                restart_web
            ),
        );
        Ok::<_, String>(applied)
    })
    .await;

    match res {
        Ok(Ok(applied)) => Json(applied).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_fleet_push_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<FleetPushUpgradeRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }

    let (caller, _) = verified_audit_caller(&state, &headers);
    let local_node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());

    // Deduplicate requested node IDs while scheduling remote nodes BEFORE the local admin node
    // (so if `restart_daemon` or `restart_web` is set on the local node, it finishes pushing all
    // remote nodes before restarting itself).
    let mut seen = BTreeSet::new();
    let mut remote_nodes: Vec<String> = Vec::new();
    let mut include_local = false;
    for raw in &req.nodes {
        let nid = raw.trim();
        if nid.is_empty() {
            continue;
        }
        let canonical = if nid == "local" || nid == local_node_id {
            local_node_id.as_str()
        } else {
            nid
        };
        if !seen.insert(canonical.to_owned()) {
            continue;
        }
        if canonical == local_node_id {
            include_local = true;
        } else {
            remote_nodes.push(canonical.to_owned());
        }
    }
    if remote_nodes.is_empty() && !include_local {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "select at least one node to upgrade"
            })),
        )
            .into_response();
    }

    // 1. Resolve target release tag on this admin node.
    let raw_tag = req.tag.clone();
    let tag_res = tokio::task::spawn_blocking(move || match raw_tag {
        Some(ref t) if !t.trim().is_empty() => fleet::normalize_release_tag(t),
        _ => fleet::resolve_latest_github_tag(fleet::DEFAULT_AGENT_REPO, false),
    })
    .await;
    let tag = match tag_res {
        Ok(Ok(t)) => t,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };

    // 2. Probe target triple + current version for each requested node.
    struct NodePlan {
        node_id: String,
        is_local: bool,
        target: String,
        prev_version: String,
    }
    let mut plans: Vec<NodePlan> = Vec::new();
    let mut results: Vec<FleetPushNodeResult> = Vec::new();

    for nid in remote_nodes {
        let Some(ref hive) = state.hive else {
            results.push(FleetPushNodeResult {
                node_id: nid,
                target: None,
                prev_version: None,
                ok: false,
                installed_path: None,
                bytes_pushed: 0,
                duration_ms: 0,
                restart_scheduled: false,
                error: Some("Hive Mesh is not active on this server".to_owned()),
            });
            continue;
        };
        match call_internal_json_on_remote_node(hive, &nid, "GET", "api/fleet/info", b"").await {
            Ok(bytes) => match serde_json::from_slice::<FleetNodeInfo>(&bytes) {
                Ok(info) => {
                    plans.push(NodePlan {
                        node_id: nid,
                        is_local: false,
                        target: info.target,
                        prev_version: info.version,
                    });
                }
                Err(err) => results.push(FleetPushNodeResult {
                    node_id: nid,
                    target: None,
                    prev_version: None,
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: 0,
                    restart_scheduled: false,
                    error: Some(format!("invalid fleet info response: {err}")),
                }),
            },
            Err(err) => results.push(FleetPushNodeResult {
                node_id: nid,
                target: None,
                prev_version: None,
                ok: false,
                installed_path: None,
                bytes_pushed: 0,
                duration_ms: 0,
                restart_scheduled: false,
                error: Some(if err.starts_with("HTTP 404") {
                    "target node is running a pre-fleet version without `/api/fleet/upgrade/*`"
                        .to_owned()
                } else {
                    err
                }),
            }),
        }
    }

    if include_local {
        plans.push(NodePlan {
            node_id: local_node_id.clone(),
            is_local: true,
            target: fleet::detect_current_target().to_owned(),
            prev_version: workbench_proto::APP_VERSION.to_owned(),
        });
    }

    // 3. Download + SHA-256 verify each unique target archive ONCE into bounded local cache.
    let unique_targets: BTreeSet<String> = plans.iter().map(|p| p.target.clone()).collect();
    let mut cached_assets: HashMap<String, Result<fleet::CachedReleaseAsset, String>> =
        HashMap::new();
    for target in unique_targets {
        let tag_c = tag.clone();
        let target_c = target.clone();
        let asset_res = tokio::task::spawn_blocking(move || {
            fleet::ensure_cached_release_asset(fleet::DEFAULT_AGENT_REPO, &tag_c, &target_c)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        cached_assets.insert(target, asset_res);
    }

    // 4. Push chunks + apply on remote nodes first, then apply locally if requested.
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;

    for plan in plans {
        let started = Instant::now();
        let asset = match cached_assets.get(&plan.target) {
            Some(Ok(a)) => a.clone(),
            Some(Err(err)) => {
                results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled: false,
                    error: Some(err.clone()),
                });
                continue;
            }
            None => continue,
        };

        if plan.is_local {
            let restart_daemon = req.restart_daemon;
            let restart_web = req.restart_web;
            let caller_c = caller.clone();
            let prev_ver = plan.prev_version.clone();
            let asset_path = asset.path.clone();
            let asset_sha = asset.sha256.clone();
            let local_res = tokio::task::spawn_blocking(move || {
                let (dst, sha) = fleet::verify_and_install_archive(&asset_path, &asset_sha, None)?;
                let restart_scheduled = if restart_daemon || restart_web {
                    fleet::schedule_delayed_restart(dst.clone(), restart_daemon, restart_web);
                    true
                } else {
                    false
                };
                let short_sha: String = sha.chars().take(12).collect();
                append_config_audit(
                    &caller_c,
                    "fleet_upgrade",
                    &format!(
                        "local prev={} installed={} sha256={} restart_daemon={} restart_web={}",
                        prev_ver,
                        dst.display(),
                        short_sha,
                        restart_daemon,
                        restart_web
                    ),
                );
                Ok::<_, String>((dst.display().to_string(), restart_scheduled))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);

            match local_res {
                Ok((installed_path, restart_scheduled)) => results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: true,
                    installed_path: Some(installed_path),
                    bytes_pushed: asset.bytes,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled,
                    error: None,
                }),
                Err(err) => results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled: false,
                    error: Some(err),
                }),
            }
            continue;
        }

        // Remote push: read cached archive bytes, stream 384 KiB base64 chunks, then apply.
        let Some(ref hive) = state.hive else {
            continue;
        };
        let asset_path = asset.path.clone();
        let raw_bytes = match tokio::task::spawn_blocking(move || std::fs::read(&asset_path))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| format!("failed reading cached archive: {e}")))
        {
            Ok(b) => b,
            Err(err) => {
                results.push(FleetPushNodeResult {
                    node_id: plan.node_id,
                    target: Some(plan.target),
                    prev_version: Some(plan.prev_version),
                    ok: false,
                    installed_path: None,
                    bytes_pushed: 0,
                    duration_ms: started.elapsed().as_millis() as u64,
                    restart_scheduled: false,
                    error: Some(err),
                });
                continue;
            }
        };

        let upload_id = format!("flt-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let total_bytes = raw_bytes.len() as u64;
        let mut offset = 0usize;
        let mut push_err: Option<String> = None;

        while offset < raw_bytes.len() {
            let end = (offset + fleet::FLEET_CHUNK_BYTES).min(raw_bytes.len());
            let chunk_body = serde_json::json!({
                "upload_id": upload_id,
                "filename": asset.filename,
                "offset": offset as u64,
                "total_bytes": total_bytes,
                "data_b64": b64.encode(&raw_bytes[offset..end]),
            });
            let payload = serde_json::to_vec(&chunk_body).unwrap_or_default();
            if let Err(err) = call_internal_json_on_remote_node(
                hive,
                &plan.node_id,
                "POST",
                "api/fleet/upgrade/chunk",
                &payload,
            )
            .await
            {
                push_err = Some(format!("chunk at offset {offset} failed: {err}"));
                break;
            }
            offset = end;
        }

        if let Some(err) = push_err {
            results.push(FleetPushNodeResult {
                node_id: plan.node_id,
                target: Some(plan.target),
                prev_version: Some(plan.prev_version),
                ok: false,
                installed_path: None,
                bytes_pushed: offset as u64,
                duration_ms: started.elapsed().as_millis() as u64,
                restart_scheduled: false,
                error: Some(err),
            });
            continue;
        }

        let apply_body = serde_json::json!({
            "upload_id": upload_id,
            "filename": asset.filename,
            "sha256": asset.sha256,
            "restart_daemon": req.restart_daemon,
            "restart_web": req.restart_web,
        });
        let apply_payload = serde_json::to_vec(&apply_body).unwrap_or_default();
        match call_internal_json_on_remote_node(
            hive,
            &plan.node_id,
            "POST",
            "api/fleet/upgrade/apply",
            &apply_payload,
        )
        .await
        {
            Ok(resp_bytes) => {
                match serde_json::from_slice::<fleet::ApplyUpgradeResult>(&resp_bytes) {
                    Ok(applied) => results.push(FleetPushNodeResult {
                        node_id: plan.node_id,
                        target: Some(plan.target),
                        prev_version: Some(applied.prev_version),
                        ok: applied.ok,
                        installed_path: Some(applied.installed_path),
                        bytes_pushed: total_bytes,
                        duration_ms: started.elapsed().as_millis() as u64,
                        restart_scheduled: applied.restart_scheduled,
                        error: None,
                    }),
                    Err(err) => results.push(FleetPushNodeResult {
                        node_id: plan.node_id,
                        target: Some(plan.target),
                        prev_version: Some(plan.prev_version),
                        ok: false,
                        installed_path: None,
                        bytes_pushed: total_bytes,
                        duration_ms: started.elapsed().as_millis() as u64,
                        restart_scheduled: false,
                        error: Some(format!("decode apply result: {err}")),
                    }),
                }
            }
            Err(err) => results.push(FleetPushNodeResult {
                node_id: plan.node_id,
                target: Some(plan.target),
                prev_version: Some(plan.prev_version),
                ok: false,
                installed_path: None,
                bytes_pushed: total_bytes,
                duration_ms: started.elapsed().as_millis() as u64,
                restart_scheduled: false,
                error: Some(format!("apply failed: {err}")),
            }),
        }
    }

    let all_ok = results.iter().all(|r| r.ok);
    let node_list: Vec<&str> = results.iter().map(|r| r.node_id.as_str()).collect();
    append_config_audit(
        &caller,
        "fleet_push_upgrade",
        &format!("tag={tag} nodes=[{}] all_ok={all_ok}", node_list.join(",")),
    );

    Json(serde_json::json!({
        "ok": all_ok,
        "tag": tag,
        "results": results,
    }))
    .into_response()
}
