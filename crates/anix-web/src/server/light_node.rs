use super::*;

// ─────────────────────────────── Light / IoT Node Capability Protocol (Plan C) ───────────────────────────────

pub(super) fn default_chat_timeout_sec() -> u64 {
    60
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct NodeDescribeQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) force: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(super) struct HiveNodeChatRequest {
    message: String,
    #[serde(default)]
    target_cap: Option<String>,
    #[serde(default = "default_chat_timeout_sec")]
    timeout_sec: u64,
}

pub(super) fn build_fallback_node_describe(
    node_id: &str,
    topo: &anix_hive::TopologySnapshot,
) -> (NodeDescribeSchema, bool, bool) {
    let peer = topo.peers.iter().find(|p| p.id == node_id);
    let (caps, labels, os, arch) = if let Some(p) = peer {
        (
            p.capabilities.clone(),
            p.labels.clone(),
            p.labels.get("os").cloned().unwrap_or_default(),
            p.labels.get("arch").cloned().unwrap_or_default(),
        )
    } else if topo.node_id == node_id {
        (
            topo.capabilities.clone(),
            topo.labels.clone(),
            topo.os.clone(),
            topo.arch.clone(),
        )
    } else {
        (Vec::new(), BTreeMap::new(), String::new(), String::new())
    };

    let describe_cap = format!("describe.{node_id}");
    let tool_cap = format!("tool.{node_id}");
    let has_describe = caps.iter().any(|c| c == &describe_cap);
    let has_tool = caps.iter().any(|c| c == &tool_cap);
    let runtime = labels.get("runtime").cloned().unwrap_or_default();
    let kind = labels
        .get("node_kind")
        .or_else(|| labels.get("kind"))
        .cloned()
        .unwrap_or_else(|| "iot".to_owned());

    let user_caps: Vec<String> = caps
        .iter()
        .filter(|c| {
            !c.starts_with("ping.")
                && !c.starts_with("describe.")
                && !c.starts_with("tool.")
                && !c.starts_with("spawn.")
                && !c.starts_with("exec.")
                && !c.starts_with("notify.")
        })
        .cloned()
        .collect();

    let schema = NodeDescribeSchema {
        schema_version: 1,
        node_id: node_id.to_owned(),
        kind,
        runtime,
        os,
        arch,
        supports_chat: true,
        supports_tool_direct: Some(has_tool),
        supports_history: None,
        supports_set_model: None,
        model: None,
        dialect: None,
        models: Vec::new(),
        labels,
        capabilities: user_caps,
        actions: Vec::new(),
    };
    (schema, has_describe, has_tool)
}

pub(super) fn merge_describe_with_topology(
    mut parsed: NodeDescribeSchema,
    node_id: &str,
    fallback: &NodeDescribeSchema,
    has_tool_cap: bool,
) -> NodeDescribeSchema {
    if parsed.node_id.is_empty() {
        parsed.node_id = node_id.to_owned();
    }
    if parsed.runtime.is_empty() {
        parsed.runtime = fallback.runtime.clone();
    }
    if parsed.os.is_empty() {
        parsed.os = fallback.os.clone();
    }
    if parsed.arch.is_empty() {
        parsed.arch = fallback.arch.clone();
    }
    if parsed.labels.is_empty() {
        parsed.labels = fallback.labels.clone();
    }
    if parsed.capabilities.is_empty() {
        parsed.capabilities = fallback.capabilities.clone();
    }
    if parsed.supports_tool_direct.is_none() {
        parsed.supports_tool_direct = Some(has_tool_cap || !parsed.actions.is_empty());
    }
    parsed
}

pub(super) async fn api_hive_node_describe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<NodeDescribeQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let node_id = node_id.trim().to_owned();
    if node_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "node_id is required" })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    // Use the resolved caller principal (supports local-pairing, signed-proxy, and Auth Plugins)
    // plus the gateway signing identity so multi-user chat histories stay cleanly scoped.
    let chat_scope = hive.mesh_shared.pq_config().and_then(|pq| {
        let session = if principal.is_local_owner() {
            headers
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|c| state.web_auth.verify_cookie_header(c))
                .unwrap_or_else(|| "local".to_owned())
        } else {
            principal.canonical_id()
        };
        let caller = (
            pq.cert.key_fingerprint().ok()?,
            &pq.cert.payload.node_id,
            session,
        );
        Some(serde_json::json!({
            "cluster_fp": pq.verifier.cluster_fp(),
            "caller": hive_auth::sha256_hex(&serde_json::to_vec(&caller).ok()?),
        }))
    });
    let topo = hive.mesh_shared.topology_snapshot();
    let (fallback_schema, has_describe, has_tool) = build_fallback_node_describe(&node_id, &topo);
    let should_probe = has_describe || q.force.unwrap_or(false);

    if !should_probe {
        return Json(serde_json::json!({
            "ok": true,
            "source": "fallback",
            "latency_ms": 0,
            "chat_scope": chat_scope,
            "schema": fallback_schema,
        }))
        .into_response();
    }

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = format!("cap://describe.{node_id}");
    let started = std::time::Instant::now();
    let probe = tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            "",
            true,
            8,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;

    match probe {
        Ok(Ok((0, reply))) => match serde_json::from_str::<NodeDescribeSchema>(reply.trim()) {
            Ok(parsed) => {
                let merged =
                    merge_describe_with_topology(parsed, &node_id, &fallback_schema, has_tool);
                Json(serde_json::json!({
                    "ok": true,
                    "source": "describe",
                    "latency_ms": latency_ms,
                    "chat_scope": chat_scope,
                    "schema": merged,
                }))
                .into_response()
            }
            Err(err) => Json(serde_json::json!({
                "ok": true,
                "source": "fallback",
                "latency_ms": latency_ms,
                "describe_error": format!("invalid describe JSON: {err}"),
                "chat_scope": chat_scope,
                "schema": fallback_schema,
            }))
            .into_response(),
        },
        Ok(Ok((code, reply))) => Json(serde_json::json!({
            "ok": true,
            "source": "fallback",
            "latency_ms": latency_ms,
            "describe_error": if reply.trim().is_empty() {
                format!("describe exited with code {code}")
            } else {
                reply
            },
            "chat_scope": chat_scope,
            "schema": fallback_schema,
        }))
        .into_response(),
        Ok(Err(err)) => Json(serde_json::json!({
            "ok": true,
            "source": "fallback",
            "latency_ms": latency_ms,
            "describe_error": err,
            "chat_scope": chat_scope,
            "schema": fallback_schema,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_hive_node_tool(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ToolInvokeRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    let tool_name = req.tool.trim().to_owned();
    if node_id.is_empty() || tool_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "node_id and tool name are required"
            })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    let args = if req.args.is_null() {
        serde_json::json!({})
    } else {
        req.args
    };
    let payload = serde_json::to_string(&ToolInvokeRequest {
        tool: tool_name,
        args,
        timeout_sec: None,
    })
    .expect("JSON tool arguments");

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = format!("cap://tool.{node_id}");
    let timeout_sec = req.timeout_sec.unwrap_or(15).clamp(1, 60);
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            &payload,
            true,
            timeout_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let parsed = serde_json::from_str::<serde_json::Value>(reply.trim()).ok();
            Json(ToolInvokeResponse {
                ok: Some(exit_code == 0),
                exit_code: Some(exit_code),
                latency_ms: Some(latency_ms),
                raw: Some(reply),
                result: Some(parsed.unwrap_or_default()),
                ..Default::default()
            })
            .into_response()
        }
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(ToolInvokeResponse {
                ok: Some(false),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                error: Some(err),
                ..Default::default()
            }),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_hive_node_chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveNodeChatRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    let msg = req.message.trim().to_owned();
    if node_id.is_empty() || msg.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "node_id and message are required"
            })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    let target = req
        .target_cap
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|cap| {
            if cap.starts_with("cap://") || cap.starts_with("peer://") {
                cap.to_owned()
            } else {
                format!("cap://{cap}")
            }
        })
        .unwrap_or_else(|| format!("peer://{node_id}"));

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target_for_resp = target.clone();
    let timeout_sec = req.timeout_sec.clamp(1, 120);
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            &msg,
            true,
            timeout_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => Json(serde_json::json!({
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "latency_ms": started.elapsed().as_millis() as u64,
            "target": target_for_resp,
            "reply": reply,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "latency_ms": started.elapsed().as_millis() as u64,
                "target": target_for_resp,
                "error": err,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_hive_node_ping(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = node_id.trim().to_owned();
    if node_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "node_id is required" })),
        )
            .into_response();
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server"
            })),
        )
            .into_response();
    };

    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = format!("cap://ping.{node_id}");
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            "ping",
            true,
            8,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((exit_code, reply))) => Json(serde_json::json!({
            "ok": exit_code == 0,
            "exit_code": exit_code,
            "latency_ms": started.elapsed().as_millis() as u64,
            "reply": reply,
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "ok": false,
                "latency_ms": started.elapsed().as_millis() as u64,
                "error": err,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}
