use super::*;

// ─────────────────────────────── Node Configuration Management APIs ───────────────────────────────

pub(super) fn verified_audit_caller(state: &AppState, headers: &HeaderMap) -> (String, bool) {
    if state.local_ipc
        && let Some(raw) = headers
            .get("x-anix-verified-caller")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let is_remote = raw != "local:admin";
        return (raw.to_owned(), is_remote);
    }
    ("local:web".to_owned(), false)
}

pub(super) fn node_config_paths(state: &AppState) -> NodeConfigPaths {
    NodeConfigPaths::default_with_anix_path(state.engine.anix_config_path())
}

/// Strictly enforce that daemon-to-daemon secret export/bundle endpoints can NEVER be called from
/// a browser (`proxy.rs` strips `x-anix-verified-caller`; only `mesh_http` / `relay` stamp it after
/// PQ ML-DSA-65 + admin ACL verification).
pub(super) fn require_daemon_peer_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<String, Response> {
    if state.local_ipc
        && let Some(raw) = headers
            .get("x-anix-verified-caller")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Ok(raw.to_owned());
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "ok": false,
            "error": "daemon-to-daemon config bundle endpoints are restricted to authenticated Hive peers"
        })),
    )
        .into_response())
}

pub(super) fn build_node_config_snapshot(state: &AppState) -> Result<NodeConfigSnapshot, String> {
    let paths = node_config_paths(state);
    let (defaults, providers) = read_anix_config_view(&paths.anix_config)?;
    let compact = read_anix_compact_view(&paths.anix_config)?;
    let models_toml = read_models_toml_raw(&paths.models_toml);
    let agent = state.engine.agent_prefs_view();
    let agents = list_agent_files(&paths.agents_dir);
    let sync_state = load_node_sync_state(&paths.sync_state);
    let snapshots = list_config_snapshots(&paths);
    let cluster_baseline =
        load_cluster_baseline(&paths.cluster_baseline).map(|b| b.to_redacted_view());
    let hive = state.hive.as_ref().map(|h| {
        let hive_path = anix_hive::resolve_default_config_path();
        let fallback_id = h.mesh_shared.node_id.as_str();
        read_hive_node_config(&hive_path, fallback_id).unwrap_or_else(|_| {
            workbench_core::node_config::HiveNodeConfigView {
                config_path: hive_path.display().to_string(),
                exists: false,
                node_id: fallback_id.to_owned(),
                spawner_enabled: true,
                spawner_max_agents: 8,
                ..Default::default()
            }
        })
    });
    let audit_recent = read_recent_config_audit(15);
    Ok(NodeConfigSnapshot {
        ok: true,
        config_path: paths.anix_config.display().to_string(),
        defaults,
        compact,
        models_toml,
        providers,
        agent,
        agents,
        sync_state,
        snapshots,
        cluster_baseline,
        hive,
        audit_recent,
    })
}

pub(super) async fn api_config_get_node(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_node_config_snapshot(&st)).await {
        Ok(Ok(snap)) => Json(snap).into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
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

pub(super) async fn api_config_update_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ProvidersUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, "edit:providers", None);
        let summary = update_anix_config(&paths.anix_config, &req)?;
        append_config_audit(&caller, "providers", &summary);
        let _ = st.engine.reload_anix_providers(false);
        st.engine.spawn_models_refresh();
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_test_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let eng = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || eng.reload_anix_providers(true)).await;
    *state.host_cache.write().await = None;
    match res {
        Ok(Ok(summary)) => Json(serde_json::json!({
            "ok": true,
            "provider_count": summary.provider_count,
            "model_count": summary.known_models.len(),
            "known_models": summary.known_models,
            "default_provider": summary.default_provider,
            "default_model": summary.default_model,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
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

#[derive(Debug, Deserialize)]
pub(super) struct ProviderSyncRequest {
    provider_names: Vec<String>,
    target_nodes: Vec<String>,
    #[serde(default)]
    sync_defaults: bool,
}

pub(super) async fn call_internal_json_on_remote_node(
    hive: &HiveWebState,
    node_id: &str,
    method: &str,
    api_path: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let shared = Arc::clone(&hive.mesh_shared);
    let target = node_id.to_owned();
    let direct_addr =
        tokio::task::spawn_blocking(move || anix_hive::resolve_node_http_addr(&shared, &target))
            .await
            .ok()
            .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return Err(format!("node `{node_id}` is unreachable"));
    }

    let clean_path = api_path.trim_start_matches('/');
    if let Some(ref addr) = direct_addr {
        let timeout = if relay_fallback.is_some() {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(6)
        };
        if let Ok(Ok(tcp)) =
            tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await
        {
            let sender_opt = if let Some(pq_cfg) = hive.mesh_shared.pq_config() {
                if let Ok(Ok(pq_stream)) =
                    tokio::time::timeout(Duration::from_secs(8), connect_pq_async(tcp, &pq_cfg))
                        .await
                    && let Ok((s, conn)) = hyper::client::conn::http1::handshake(
                        hyper_util::rt::TokioIo::new(pq_stream),
                    )
                    .await
                {
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    Some(s)
                } else {
                    None
                }
            } else if let Ok((s, conn)) =
                hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tcp)).await
            {
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Some(s)
            } else {
                None
            };

            if let Some(mut sender) = sender_opt {
                let uri = format!("/v1/workbench/{clean_path}")
                    .parse::<Uri>()
                    .map_err(|e| format!("invalid URI: {e}"))?;
                let mut builder = hyper::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONNECTION, "close");
                if let Ok(hv) = HeaderValue::from_str(addr) {
                    builder = builder.header(header::HOST, hv);
                }
                if let Some(tok) = hive.mesh_shared.token() {
                    if let Ok(hv) = HeaderValue::from_str(&tok) {
                        builder = builder.header("x-hive-token", hv);
                    }
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                        builder = builder.header(header::AUTHORIZATION, hv);
                    }
                }
                let req = builder
                    .body(Body::from(payload.to_vec()))
                    .map_err(|e| format!("build request: {e}"))?;
                let resp = sender
                    .send_request(req)
                    .await
                    .map_err(|e| format!("request failed: {e}"))?;
                let status = resp.status();
                let body_bytes = axum::body::to_bytes(Body::new(resp.into_body()), 1024 * 1024)
                    .await
                    .unwrap_or_default();
                if status.is_success() {
                    return Ok(body_bytes.to_vec());
                }
                let msg = String::from_utf8_lossy(&body_bytes);
                return Err(format!("HTTP {}: {}", status.as_u16(), msg.trim()));
            }
        }
    }

    if let Some(relay) = relay_fallback {
        let resp = relay
            .tunnel_http(
                node_id,
                method.to_owned(),
                format!("/{clean_path}"),
                vec![("content-type".into(), "application/json".into())],
                payload.to_vec(),
                Duration::from_secs(20),
            )
            .await?;
        if (200..300).contains(&resp.status) {
            return Ok(resp.body);
        }
        let msg = String::from_utf8_lossy(&resp.body);
        return Err(format!("HTTP {}: {}", resp.status, msg.trim()));
    }

    Err(format!("failed connecting to `{node_id}`"))
}

pub(super) async fn send_internal_json_to_remote_node(
    hive: &HiveWebState,
    node_id: &str,
    method: &str,
    api_path: &str,
    payload: &[u8],
) -> Result<(), String> {
    call_internal_json_on_remote_node(hive, node_id, method, api_path, payload)
        .await
        .map(|_| ())
}

/// Daemon-to-daemon provider sync: reads secrets from THIS daemon's `config.toml` and ships them
/// directly to target Hive nodes over APQT/1 or Blind-E2E Relay Tunnel (secrets never enter browser).
pub(super) async fn api_config_sync_providers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ProviderSyncRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this host"
            })),
        )
            .into_response();
    };
    if req.provider_names.is_empty() || req.target_nodes.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "select at least one provider and one target node"
            })),
        )
            .into_response();
    }

    let (caller, _) = verified_audit_caller(&state, &headers);
    let cfg_path = state.engine.anix_config_path();
    let names = req.provider_names.clone();
    let sync_defaults = req.sync_defaults;
    let payload_res = tokio::task::spawn_blocking(move || {
        let mut upserts = Vec::new();
        for name in &names {
            upserts.push(read_provider_for_daemon_sync(&cfg_path, name.trim())?);
        }
        let defaults = if sync_defaults {
            let (defs, _) = read_anix_config_view(&cfg_path)?;
            Some(AnixDefaultsView {
                model: defs.model,
                ..Default::default()
            })
        } else {
            None
        };
        serde_json::to_vec(&ProvidersUpdateRequest {
            defaults,
            upsert: upserts,
            delete: Vec::new(),
        })
        .map_err(|e| format!("encode sync payload: {e}"))
    })
    .await;

    let payload = match payload_res {
        Ok(Ok(bytes)) => bytes,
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

    let mut results = Vec::new();
    let mut all_ok = true;
    for target in &req.target_nodes {
        let node = target.trim();
        if node.is_empty() || node == hive.mesh_shared.node_id {
            continue;
        }
        match send_internal_json_to_remote_node(hive, node, "PUT", "api/config/providers", &payload)
            .await
        {
            Ok(()) => results.push(serde_json::json!({ "node_id": node, "ok": true })),
            Err(err) => {
                all_ok = false;
                results.push(serde_json::json!({ "node_id": node, "ok": false, "error": err }));
            }
        }
    }

    let summary = format!(
        "sync [{}] -> [{}]",
        req.provider_names.join(","),
        req.target_nodes.join(",")
    );
    append_config_audit(&caller, "providers_sync", &summary);

    Json(serde_json::json!({
        "ok": all_ok,
        "results": results,
    }))
    .into_response()
}

pub(super) async fn api_config_update_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AgentPrefsUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, "edit:agent", None);
        let summary = st.engine.update_agent_prefs(&req)?;
        append_config_audit(&caller, "agent", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_update_hive(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveNodeConfigUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this node"
            })),
        )
            .into_response();
    };
    let (caller, is_remote) = verified_audit_caller(&state, &headers);
    let reconcile_tx = hive.reconcile_tx.clone();
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let hive_path = anix_hive::resolve_default_config_path();
        let summary = update_hive_node_config(&hive_path, &req, is_remote)?;
        append_config_audit(&caller, "hive", &summary);
        if let Some(ref tx) = reconcile_tx {
            let _ = tx.send(Some(hive_path));
        }
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_update_anix(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AnixConfigUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, "edit:anix", None);
        let mut parts = Vec::new();
        if let Some(ref defs) = req.defaults {
            let s = update_anix_config(
                &paths.anix_config,
                &ProvidersUpdateRequest {
                    defaults: Some(defs.clone()),
                    upsert: Vec::new(),
                    delete: Vec::new(),
                },
            )?;
            parts.push(s);
        }
        if let Some(ref comp) = req.compact {
            let s = update_anix_compact_config(&paths.anix_config, comp)?;
            parts.push(s);
        }
        if let Some(ref mt) = req.models_toml {
            write_models_toml_validated(&paths.models_toml, mt)?;
            parts.push("models.toml".to_owned());
        }
        let summary = if parts.is_empty() {
            "no-op".to_owned()
        } else {
            parts.join(", ")
        };
        append_config_audit(&caller, "anix", &summary);
        st.engine.reload_local_configs_from_disk();
        st.engine.spawn_models_refresh();
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_put_agent_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AgentFileUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, &format!("edit:agent-file:{name}"), None);
        let saved = save_agent_file(&paths.agents_dir, &name, &req.content)?;
        let summary = format!("save:{saved}");
        append_config_audit(&caller, "agents", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_delete_agent_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let _ = capture_config_snapshot(&paths, &format!("delete:agent-file:{name}"), None);
        let removed = delete_agent_file(&paths.agents_dir, &name)?;
        let summary = if removed {
            format!("delete:{name}")
        } else {
            format!("missing:{name}")
        };
        append_config_audit(&caller, "agents", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_update_sync_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(policy): Json<NodeSyncPolicy>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        sync_st.policy = policy;
        sync_st.policy.normalize();
        save_node_sync_state(&paths.sync_state, &sync_st)?;
        let summary = format!(
            "auto_sync(anix={},providers={},agent={}) pinned_providers={} pinned_agents={} pin_shell={}",
            sync_st.policy.auto_sync_anix,
            sync_st.policy.auto_sync_providers,
            sync_st.policy.auto_sync_agent,
            sync_st.policy.pinned_providers.len(),
            sync_st.policy.pinned_agents.len(),
            sync_st.policy.pin_local_shell
        );
        append_config_audit(&caller, "sync_policy", &summary);
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

#[derive(Debug, Deserialize)]
pub(super) struct RollbackConfigRequest {
    snapshot_id: String,
}

pub(super) async fn api_config_rollback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<RollbackConfigRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let summary = restore_config_snapshot(&paths, req.snapshot_id.trim())?;
        append_config_audit(&caller, "rollback", &summary);
        st.engine.reload_local_configs_from_disk();
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((summary, snap))
    })
    .await;
    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

pub(super) async fn api_config_cluster_meta(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let st = state.clone();
    let meta = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.meta())
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    Json(meta).into_response()
}

pub(super) async fn api_config_cluster_get_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        load_cluster_baseline(&paths.cluster_baseline)
    })
    .await
    {
        Ok(Some(bundle)) => Json(bundle).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "no cluster baseline stored on this node" })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_config_cluster_put_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(bundle): Json<ClusterConfigBundle>,
) -> Response {
    let caller = match require_daemon_peer_caller(&state, &headers) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if bundle.rev == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "cluster bundle rev must be >= 1" })),
        )
            .into_response();
    }
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let local_rev = load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.rev)
            .unwrap_or(0);
        if bundle.rev < local_rev {
            return Ok::<_, String>((
                false,
                format!("ignored stale rev {} < {}", bundle.rev, local_rev),
            ));
        }
        save_cluster_baseline(&paths.cluster_baseline, &bundle)?;
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        if sync_st.policy.any_auto_sync() && bundle.rev > sync_st.applied_cluster_rev {
            let (applied, summary) =
                apply_cluster_bundle_to_node(&paths, &bundle, &mut sync_st, None)?;
            if applied {
                append_config_audit(
                    &caller,
                    "cluster_autosync",
                    &format!("rev={} from={} ({summary})", bundle.rev, bundle.source_node),
                );
                st.engine.reload_local_configs_from_disk();
                return Ok((true, summary));
            }
        }
        Ok((false, format!("stored baseline rev={}", bundle.rev)))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((applied, summary))) => Json(serde_json::json!({
            "ok": true,
            "applied": applied,
            "summary": summary,
        }))
        .into_response(),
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

#[derive(Debug, Deserialize)]
pub(super) struct InternalExportRequest {
    sections: ConfigSectionSelection,
    #[serde(default)]
    provider_names: Option<Vec<String>>,
    next_rev: u64,
}

pub(super) async fn api_config_internal_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<InternalExportRequest>,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let self_id = st
            .hive
            .as_ref()
            .map(|h| h.mesh_shared.node_id.clone())
            .unwrap_or_else(|| "local".to_owned());
        let existing = load_cluster_baseline(&paths.cluster_baseline);
        export_node_config_bundle(
            &paths,
            &self_id,
            req.next_rev,
            req.sections,
            req.provider_names.as_deref(),
            existing.as_ref(),
        )
    })
    .await;
    match res {
        Ok(Ok(bundle)) => Json(bundle).into_response(),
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

#[derive(Debug, Deserialize)]
pub(super) struct ClusterPromoteRequest {
    /// Node whose validated local config is promoted to Cluster Baseline (defaults to this node).
    #[serde(default)]
    source_node_id: Option<String>,
    sections: ConfigSectionSelection,
    #[serde(default)]
    provider_names: Option<Vec<String>>,
    /// When `true` (default), verify providers on `source_node_id` via `anix models --json` before promoting.
    #[serde(default = "default_true_serde")]
    require_provider_test: bool,
    /// Optional explicit peer list to push to (defaults to all online Hive peers).
    #[serde(default)]
    target_nodes: Option<Vec<String>>,
}

pub(super) fn default_true_serde() -> bool {
    true
}

/// Promote ANY node's validated config into the leaderless Cluster Baseline (`rev + 1`) and
/// distribute it daemon-to-daemon to online peers (respecting each peer's `auto_sync_*` & pins).
pub(super) async fn api_config_cluster_promote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ClusterPromoteRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if !req.sections.any() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "select at least one config section (anix, providers, or agent)"
            })),
        )
            .into_response();
    }

    let (caller, _) = verified_audit_caller(&state, &headers);
    let local_node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());
    let source_node = req
        .source_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&local_node_id)
        .to_owned();
    let source_is_local = source_node == local_node_id;

    // 1. Pre-flight provider validation on the source node so broken configs can never pollute the cluster!
    if req.sections.providers && req.require_provider_test {
        if source_is_local {
            let st_chk = state.clone();
            let has_local_provs = tokio::task::spawn_blocking(move || {
                let paths = node_config_paths(&st_chk);
                read_anix_config_view(&paths.anix_config)
                    .map(|(_, p)| !p.is_empty())
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if !has_local_provs {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("pre-flight check blocked promote: `{source_node}` has 0 configured providers")
                    })),
                )
                    .into_response();
            }
            let eng = state.engine.clone();
            match tokio::task::spawn_blocking(move || eng.reload_anix_providers(true)).await {
                Ok(Ok(summary))
                    if summary.provider_count > 0 && !summary.known_models.is_empty() => {}
                Ok(Ok(_)) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": format!("pre-flight check blocked promote: `{source_node}` returned 0 working models")
                        })),
                    )
                        .into_response();
                }
                Ok(Err(err)) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": format!("pre-flight provider test failed on `{source_node}`: {err}")
                        })),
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
            }
        } else {
            let Some(ref hive) = state.hive else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not enabled" })),
                )
                    .into_response();
            };
            match call_internal_json_on_remote_node(
                hive,
                &source_node,
                "POST",
                "api/config/providers/test",
                b"{}",
            )
            .await
            {
                Ok(bytes) => {
                    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                    let pcount = v
                        .get("provider_count")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let mcount = v.get("model_count").and_then(|x| x.as_u64()).unwrap_or(0);
                    if pcount == 0 || mcount == 0 {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "ok": false,
                                "error": format!("pre-flight check blocked promote: `{source_node}` has {pcount} provider(s) and {mcount} working model(s)")
                            })),
                        )
                            .into_response();
                    }
                }
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": format!("pre-flight provider test failed on `{source_node}`: {err}")
                        })),
                    )
                        .into_response();
                }
            }
        }
    }

    // 2. Discover highest known cluster `rev` across local + online peers so `next_rev` is strictly monotonic.
    let st_for_rev = state.clone();
    let mut max_rev = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_for_rev);
        load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.rev)
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0);

    let online_peers: Vec<String> = state
        .hive
        .as_ref()
        .map(|h| {
            h.mesh_shared
                .topology_snapshot()
                .peers
                .into_iter()
                .filter(|p| {
                    (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                        && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
                })
                .map(|p| p.id)
                .collect()
        })
        .unwrap_or_default();

    if let Some(ref hive) = state.hive {
        for peer_id in &online_peers {
            if let Ok(bytes) = call_internal_json_on_remote_node(
                hive,
                peer_id,
                "GET",
                "api/config/cluster/meta",
                b"",
            )
            .await
                && let Ok(meta) = serde_json::from_slice::<ClusterConfigMeta>(&bytes)
            {
                max_rev = max_rev.max(meta.rev);
            }
        }
    }
    let next_rev = max_rev.saturating_add(1);

    // 3. Export daemon-to-daemon bundle from `source_node` (local OR remote!).
    let bundle_res: Result<ClusterConfigBundle, String> = if source_is_local {
        let st_exp = state.clone();
        let src = source_node.clone();
        let sec = req.sections;
        let pnames = req.provider_names.clone();
        tokio::task::spawn_blocking(move || {
            let paths = node_config_paths(&st_exp);
            let existing = load_cluster_baseline(&paths.cluster_baseline);
            export_node_config_bundle(
                &paths,
                &src,
                next_rev,
                sec,
                pnames.as_deref(),
                existing.as_ref(),
            )
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
    } else {
        let Some(ref hive) = state.hive else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not enabled" })),
            )
                .into_response();
        };
        let export_body = serde_json::json!({
            "sections": req.sections,
            "provider_names": req.provider_names,
            "next_rev": next_rev,
        });
        let bytes = serde_json::to_vec(&export_body).unwrap_or_default();
        match call_internal_json_on_remote_node(
            hive,
            &source_node,
            "POST",
            "api/config/internal/export",
            &bytes,
        )
        .await
        {
            Ok(resp_bytes) => {
                let mut exported: ClusterConfigBundle = serde_json::from_slice(&resp_bytes)
                    .map_err(|e| format!("decode export bundle: {e}"))
                    .unwrap_or_default();
                if exported.rev == 0 {
                    Err(format!(
                        "invalid empty bundle exported from `{source_node}`"
                    ))
                } else {
                    let st_m = state.clone();
                    if let Ok(Some(existing)) = tokio::task::spawn_blocking(move || {
                        let paths = node_config_paths(&st_m);
                        load_cluster_baseline(&paths.cluster_baseline)
                    })
                    .await
                    {
                        if exported.anix.is_none() {
                            exported.anix = existing.anix;
                        }
                        if exported.providers.is_none() {
                            exported.providers = existing.providers;
                        }
                        if exported.agent.is_none() {
                            exported.agent = existing.agent;
                        }
                    }
                    Ok(exported)
                }
            }
            Err(err) => Err(format!(
                "failed exporting config from `{source_node}`: {err}"
            )),
        }
    };

    let bundle = match bundle_res {
        Ok(b) => b,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };

    // 4. Persist locally (and auto-apply locally if source was remote & local auto_sync is ON).
    let st_save = state.clone();
    let bundle_local = bundle.clone();
    let caller_local = caller.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_save);
        let _ = save_cluster_baseline(&paths.cluster_baseline, &bundle_local);
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        if source_is_local {
            sync_st.applied_cluster_rev = bundle_local.rev;
            sync_st.applied_from_node = Some(bundle_local.source_node.clone());
            let _ = save_node_sync_state(&paths.sync_state, &sync_st);
        } else if sync_st.policy.any_auto_sync()
            && bundle_local.rev > sync_st.applied_cluster_rev
            && let Ok((true, summary)) =
                apply_cluster_bundle_to_node(&paths, &bundle_local, &mut sync_st, None)
        {
            append_config_audit(
                &caller_local,
                "cluster_autosync",
                &format!(
                    "rev={} from={} ({summary})",
                    bundle_local.rev, bundle_local.source_node
                ),
            );
            st_save.engine.reload_local_configs_from_disk();
        }
    })
    .await;

    // 5. Distribute bundle to online peers (each peer saves baseline & honors its own auto_sync/pins!).
    let payload = serde_json::to_vec(&bundle).unwrap_or_default();
    let push_targets: Vec<String> = req.target_nodes.unwrap_or(online_peers);
    let mut results = Vec::new();
    if let Some(ref hive) = state.hive {
        for peer in &push_targets {
            let p = peer.trim();
            if p.is_empty() || p == local_node_id {
                continue;
            }
            match call_internal_json_on_remote_node(
                hive,
                p,
                "PUT",
                "api/config/cluster/bundle",
                &payload,
            )
            .await
            {
                Ok(resp_bytes) => {
                    let v: serde_json::Value = serde_json::from_slice(&resp_bytes)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    results.push(serde_json::json!({
                        "node_id": p,
                        "ok": true,
                        "applied": v.get("applied").and_then(|x| x.as_bool()).unwrap_or(false),
                        "summary": v.get("summary").and_then(|x| x.as_str()).unwrap_or("stored"),
                    }));
                }
                Err(err) => {
                    results.push(serde_json::json!({
                        "node_id": p,
                        "ok": false,
                        "error": err,
                    }));
                }
            }
        }
    }

    append_config_audit(
        &caller,
        "cluster_promote",
        &format!("rev={} source={}", bundle.rev, bundle.source_node),
    );
    *state.host_cache.write().await = None;

    let st_snap = state.clone();
    let snap = tokio::task::spawn_blocking(move || build_node_config_snapshot(&st_snap))
        .await
        .ok()
        .and_then(Result::ok);

    Json(serde_json::json!({
        "ok": true,
        "rev": bundle.rev,
        "source_node": bundle.source_node,
        "baseline": bundle.to_redacted_view(),
        "results": results,
        "config": snap,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ClusterApplyRequest {
    sections: ConfigSectionSelection,
}

/// Manually apply the latest Cluster Baseline (pulling from peers first if stale) to THIS node,
/// honoring all local pins (`pinned_providers`, `pinned_agents`, `pin_local_shell`).
pub(super) async fn api_config_cluster_apply(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ClusterApplyRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    if !req.sections.any() {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                serde_json::json!({ "ok": false, "error": "select at least one section to apply" }),
            ),
        )
            .into_response();
    }
    let (caller, _) = verified_audit_caller(&state, &headers);
    let _ = pull_fresher_cluster_baseline_from_peers(&state, false).await;

    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st);
        let Some(bundle) = load_cluster_baseline(&paths.cluster_baseline) else {
            return Err("no Cluster Baseline exists yet — promote a validated node first".into());
        };
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        let (applied, summary) =
            apply_cluster_bundle_to_node(&paths, &bundle, &mut sync_st, Some(req.sections))?;
        if applied {
            append_config_audit(
                &caller,
                "cluster_apply",
                &format!("rev={} from={} ({summary})", bundle.rev, bundle.source_node),
            );
            st.engine.reload_local_configs_from_disk();
        }
        let snap = build_node_config_snapshot(&st)?;
        Ok::<_, String>((applied, summary, snap))
    })
    .await;

    *state.host_cache.write().await = None;
    match res {
        Ok(Ok((applied, summary, snap))) => Json(serde_json::json!({
            "ok": true,
            "applied": applied,
            "summary": summary,
            "config": snap,
        }))
        .into_response(),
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

/// Poll online Hive peers for a newer `ClusterConfigMeta.rev`, fetch the full bundle over
/// APQT/1 or Blind-E2E `anixr://` Relay, persist locally, and optionally auto-apply when
/// `auto_apply_if_enabled` is true and this node has `auto_sync_*` enabled.
pub(super) async fn pull_fresher_cluster_baseline_from_peers(
    state: &AppState,
    auto_apply_if_enabled: bool,
) -> bool {
    let Some(ref hive) = state.hive else {
        return false;
    };
    let st_local = state.clone();
    let local_rev = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_local);
        load_cluster_baseline(&paths.cluster_baseline)
            .map(|b| b.rev)
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0);

    let peers: Vec<String> = hive
        .mesh_shared
        .topology_snapshot()
        .peers
        .into_iter()
        .filter(|p| {
            (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
        })
        .map(|p| p.id)
        .collect();

    let mut best_peer: Option<(String, u64)> = None;
    for peer_id in peers {
        if let Ok(bytes) =
            call_internal_json_on_remote_node(hive, &peer_id, "GET", "api/config/cluster/meta", b"")
                .await
            && let Ok(meta) = serde_json::from_slice::<ClusterConfigMeta>(&bytes)
            && meta.rev > local_rev
            && best_peer.as_ref().is_none_or(|(_, r)| meta.rev > *r)
        {
            best_peer = Some((peer_id, meta.rev));
        }
    }

    let Some((peer_id, _)) = best_peer else {
        return false;
    };

    let Ok(bytes) =
        call_internal_json_on_remote_node(hive, &peer_id, "GET", "api/config/cluster/bundle", b"")
            .await
    else {
        return false;
    };
    let Ok(bundle) = serde_json::from_slice::<ClusterConfigBundle>(&bytes) else {
        return false;
    };
    if bundle.rev <= local_rev {
        return false;
    }

    let st_apply = state.clone();
    let applied = tokio::task::spawn_blocking(move || {
        let paths = node_config_paths(&st_apply);
        if save_cluster_baseline(&paths.cluster_baseline, &bundle).is_err() {
            return false;
        }
        if !auto_apply_if_enabled {
            return true;
        }
        let mut sync_st = load_node_sync_state(&paths.sync_state);
        if sync_st.policy.any_auto_sync()
            && bundle.rev > sync_st.applied_cluster_rev
            && let Ok((true, summary)) =
                apply_cluster_bundle_to_node(&paths, &bundle, &mut sync_st, None)
        {
            append_config_audit(
                "autosync:daemon",
                "cluster_autosync",
                &format!(
                    "pulled rev={} via={} from={} ({summary})",
                    bundle.rev, peer_id, bundle.source_node
                ),
            );
            st_apply.engine.reload_local_configs_from_disk();
        }
        true
    })
    .await
    .unwrap_or(false);

    if applied {
        *state.host_cache.write().await = None;
    }
    applied
}

/// Lightweight background loop inside `anix-agent daemon` so offline/restarting nodes converge
/// automatically to the latest Cluster Baseline `rev` whenever `auto_sync_*` is enabled.
pub async fn run_cluster_config_autosync_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    tokio::time::sleep(Duration::from_secs(8)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(45));
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let _ = pull_fresher_cluster_baseline_from_peers(&state, true).await;
        ticker.tick().await;
    }
}
