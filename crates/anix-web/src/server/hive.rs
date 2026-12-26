use super::*;

#[derive(Debug, Deserialize)]
pub(crate) struct HiveSendRequest {
    target: String,
    message: String,
    #[serde(default = "default_true")]
    wait: bool,
    #[serde(default = "default_hive_timeout")]
    timeout_sec: u64,
}

pub(super) const fn default_true() -> bool {
    true
}

pub(super) const fn default_hive_timeout() -> u64 {
    15
}

pub(crate) fn hive_status_response(hive: Option<&HiveWebState>) -> Response {
    let Some(hive) = hive else {
        return Json(serde_json::json!({
            "enabled": false,
            "hint": "Run `anix-agent hive invite` (or `anix-agent daemon restart`) to enable embedded Hive Mesh routing."
        }))
        .into_response();
    };
    let topology = hive.mesh_shared.topology_snapshot();
    Json(serde_json::json!({
        "enabled": true,
        "node_id": hive.mesh_shared.node_id,
        "advertise": hive.mesh_shared.advertise(),
        "gateway_inbox": hive.gateway_inbox.display().to_string(),
        "dlq_dir": hive.gateway_inbox.join("dead_letter").display().to_string(),
        "topology": topology,
    }))
    .into_response()
}

pub(crate) async fn hive_send_response(
    hive: Option<&HiveWebState>,
    req: HiveSendRequest,
) -> Response {
    let Some(hive) = hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not enabled on this server (run `anix-agent hive invite` or `anix-agent daemon restart`)."
            })),
        )
            .into_response();
    };
    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let target = req.target;
    let message = req.message;
    let wait = req.wait;
    let timeout_sec = req.timeout_sec.clamp(1, 120);
    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &target,
            &message,
            wait,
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
            "reply": reply,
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

#[derive(Debug, Default, Deserialize)]
pub(super) struct HiveReconcileRequest {
    #[serde(default)]
    config_path: Option<PathBuf>,
}

pub(super) async fn api_hive_reconcile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    let req: HiveReconcileRequest = if body.is_empty() {
        HiveReconcileRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let cfg_path = req
        .config_path
        .unwrap_or_else(anix_hive::resolve_default_config_path);
    if let Err(err) = anix_hive::HiveStackConfig::load(&cfg_path) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response();
    }
    if let Some(ref tx) = hive.reconcile_tx {
        let _ = tx.send(Some(cfg_path.clone()));
    }
    Json(serde_json::json!({
        "ok": true,
        "config": cfg_path.display().to_string(),
    }))
    .into_response()
}

pub(super) async fn api_hive_register(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    match serde_json::from_slice::<anix_hive::RegisterPeerPayload>(&body) {
        Ok(payload) => {
            let id = payload.card.id.clone();
            let ttl_secs = payload.ttl_secs.filter(|&s| s > 0);
            hive.mesh_shared
                .register_local_peer_with_ttl(payload.card, ttl_secs);
            Json(serde_json::json!({
                "ok": true,
                "id": id,
                "ttl_secs": ttl_secs,
            }))
            .into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!("invalid registration payload: {err}")
            })),
        )
            .into_response(),
    }
}

pub(super) async fn api_hive_unregister(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "embedded Hive is not active on this server"
            })),
        )
            .into_response();
    };
    hive.mesh_shared.unregister_local_peer(id.clone());
    Json(serde_json::json!({ "ok": true, "id": id })).into_response()
}

pub(super) async fn api_hive_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    hive_status_response(state.hive.as_ref())
}

pub(super) async fn api_hive_find(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let raw_query = uri.query().unwrap_or("");
    let (query, token, refresh) = match anix_hive::parse_find_query_string(raw_query) {
        Ok(parsed) => parsed,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    if let Err(resp) = check_auth(&state, &headers, token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Hive Mesh is not active on this host",
        );
    };
    if refresh && !is_remote_hive_caller(&headers) {
        let caps = Arc::clone(&state.plugin_caps);
        let _ = tokio::task::spawn_blocking(move || caps.evaluate_now(true)).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let topo = hive.mesh_shared.topology_snapshot();
    let matches = anix_hive::find_in_topology(&topo, &query);
    Json(serde_json::json!({
        "ok": true,
        "node_id": topo.node_id,
        "query": query,
        "count": matches.len(),
        "matches": matches,
    }))
    .into_response()
}

pub(super) async fn api_hive_send(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveSendRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    hive_send_response(state.hive.as_ref(), req).await
}

pub(super) async fn api_hive_mesh(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MeshQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({
            "ok": false,
            "entry": "",
            "local_node_id": null,
            "crawled_at_ms": 0,
            "gateways_crawled": 0,
            "errors": ["Hive Mesh is not enabled on this host."],
            "nodes": [],
            "edges": [],
            "events": []
        }))
        .into_response();
    };
    let shared = Arc::clone(&hive.mesh_shared);
    let entry = q.entry;
    match tokio::task::spawn_blocking(move || {
        let mut view = anix_hive::crawl_mesh_from_shared(&shared, entry.as_deref());
        // Fog-of-War: non-admin external users only see the local node or nodes matching their trust_domain.
        if !principal.is_admin() {
            let local_id = view.local_node_id.clone();
            let dom = principal.trust_domain().to_owned();
            view.nodes.retain(|n| {
                local_id.as_deref() == Some(n.id.as_str())
                    || n.labels
                        .get("trust_domain")
                        .is_some_and(|v| v.eq_ignore_ascii_case(&dom))
            });
            let visible: HashSet<&str> = view.nodes.iter().map(|n| n.id.as_str()).collect();
            view.edges
                .retain(|e| visible.contains(e.from.as_str()) && visible.contains(e.to.as_str()));
        }
        view
    })
    .await
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_hive_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not active on this host"
            })),
        )
            .into_response();
    };
    let topo = hive.mesh_shared.topology_snapshot();
    let adv_clean = topo
        .advertise
        .strip_prefix("anixh://")
        .unwrap_or(&topo.advertise)
        .to_string();
    let direct_uri = format!("anixh://{adv_clean}");
    let join_cmd = "anix-agent hive invite   # then run `anix-agent hive join <anixjoin1_...>` on the new node".to_owned();
    Json(serde_json::json!({
        "ok": true,
        "node_id": topo.node_id,
        "advertise": adv_clean,
        "direct_uri": direct_uri,
        "relay_url": topo.relay_url,
        "relay_connected": topo.relay_connected,
        "pq_enabled": hive.mesh_shared.pq_config().is_some(),
        "join_cmd": join_cmd,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct NotificationsQuery {
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) unread: Option<bool>,
    token: Option<String>,
}

pub(super) async fn api_hive_notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<NotificationsQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({
            "ok": true,
            "unread_count": 0,
            "notifications": [],
        }))
        .into_response();
    };
    let store = hive.mesh_shared.notifications();
    let list = store.list(q.unread.unwrap_or(false));
    let unread_count = store.unread_count();
    Json(serde_json::json!({
        "ok": true,
        "unread_count": unread_count,
        "notifications": list,
    }))
    .into_response()
}

pub(super) async fn api_hive_notification_ack(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let updated = hive.mesh_shared.notifications().ack(&id);
    Json(serde_json::json!({
        "ok": true,
        "acknowledged": updated,
        "unread_count": hive.mesh_shared.notifications().unread_count(),
    }))
    .into_response()
}

pub(super) async fn api_hive_notification_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let deleted = hive.mesh_shared.notifications().delete(&id);
    Json(serde_json::json!({
        "ok": true,
        "deleted": deleted,
        "unread_count": hive.mesh_shared.notifications().unread_count(),
    }))
    .into_response()
}

pub(super) async fn api_hive_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({
            "ok": true,
            "policy_rev": 0,
            "rules": [],
        }))
        .into_response();
    };
    let policy_rev = hive
        .mesh_shared
        .pq_config()
        .map(|p| p.verifier.policy_rev())
        .unwrap_or(0);
    let is_ca = hive.mesh_shared.admin_authority().is_some();
    let cluster_fp = hive
        .mesh_shared
        .pq_config()
        .map(|p| hive_auth::short_fp(&p.verifier.cluster_fp()));
    let ring_epoch = hive
        .mesh_shared
        .pq_config()
        .map(|p| p.verifier.ring_epoch())
        .unwrap_or(0);
    let signed_rules = hive
        .mesh_shared
        .pq_config()
        .and_then(|p| p.verifier.current_policy())
        .map(|pol| pol.payload.rules);
    let rules = signed_rules.unwrap_or_else(|| hive.mesh_shared.acl_engine().rules().to_vec());
    Json(serde_json::json!({
        "ok": true,
        "is_ca": is_ca,
        "cluster_fp": cluster_fp,
        "ring_epoch": ring_epoch,
        "policy_rev": policy_rev,
        "rules": rules,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateInviteRequest {
    #[serde(default = "default_invite_role")]
    role: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "default_invite_ttl")]
    ttl_secs: u64,
    #[serde(default = "default_invite_uses")]
    uses: u32,
}

pub(super) fn default_invite_role() -> String {
    "worker".to_owned()
}
pub(super) fn default_invite_ttl() -> u64 {
    600
}
pub(super) fn default_invite_uses() -> u32 {
    1
}

pub(super) async fn api_hive_create_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CreateInviteRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let role = match hive_auth::NodeRole::parse(&req.role) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let Some(auth_arc) = hive.mesh_shared.admin_authority() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "This host is not an active cluster admin (run on any admin node)"
            })),
        )
            .into_response();
    };
    if hive.mesh_shared.pq_config().is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "PQ identity not initialized" })),
        )
            .into_response();
    }
    let topo = hive.mesh_shared.topology_snapshot();
    let seed_addr = topo
        .advertise
        .strip_prefix("anixh://")
        .unwrap_or(&topo.advertise)
        .to_owned();
    let shareable_relay = topo
        .relay_url
        .as_deref()
        .filter(|u| {
            let low = u.to_ascii_lowercase();
            !low.contains("127.0.0.1") && !low.contains("localhost") && !low.contains("[::1]")
        })
        .map(ToOwned::to_owned);
    let tags: Vec<String> = req
        .tags
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    let ttl_secs = req.ttl_secs.clamp(60, 7 * 24 * 3600);
    let uses = req.uses.clamp(1, 100);
    let store = hive
        .mesh_shared
        .identity_store()
        .unwrap_or_else(hive_auth::IdentityStore::default_store);

    let result = {
        let Ok(mut auth) = auth_arc.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        auth.issue_ticket(
            seed_addr.clone(),
            shareable_relay.clone(),
            role,
            tags.clone(),
            ttl_secs,
            uses,
        )
        .and_then(|t| {
            store.save_admin_authority(&auth)?;
            let encoded = hive_auth::encode_enrollment_ticket(&t)?;
            Ok((t, encoded))
        })
    };

    match result {
        Ok((ticket, encoded)) => Json(serde_json::json!({
            "ok": true,
            "ticket": encoded,
            "join_cmd": format!("anix-agent hive join {encoded}"),
            "role": role.as_str(),
            "tags": tags,
            "uses": uses,
            "expires_at": ticket.payload.expires_at,
            "seed_addr": seed_addr,
            "relay_url": shareable_relay,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_hive_certs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return Json(serde_json::json!({ "ok": true, "enrolled": false })).into_response();
    };
    let Some(pq_cfg) = hive.mesh_shared.pq_config() else {
        return Json(serde_json::json!({ "ok": true, "enrolled": false })).into_response();
    };
    let ring = pq_cfg.verifier.current_ring();
    let crl = pq_cfg.verifier.current_crl();
    let local_cert = &pq_cfg.cert.payload;
    let local_fp = pq_cfg
        .cert
        .key_fingerprint()
        .map(|fp| hive_auth::short_fp(&fp))
        .unwrap_or_default();

    let mut is_ca = false;
    let mut issued = Vec::new();
    if let Some(auth_arc) = hive.mesh_shared.admin_authority()
        && let Ok(auth) = auth_arc.lock()
    {
        is_ca = auth.is_active_admin();
        for rec in auth.issued_certs() {
            let revoked = rec.revoked
                || crl.payload.revoked_serials.contains(&rec.serial)
                || crl
                    .payload
                    .revoked_nodes
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&rec.node_id));
            issued.push(serde_json::json!({
                "serial": rec.serial,
                "node_id": rec.node_id,
                "role": rec.role.as_str(),
                "tags": rec.tags,
                "key_fp": hive_auth::short_fp(&rec.key_fp),
                "issued_at": rec.issued_at,
                "revoked": revoked,
            }));
        }
    }
    let admins: Vec<_> = ring
        .payload
        .admins
        .iter()
        .map(|a| {
            serde_json::json!({
                "node_id": a.node_id,
                "key_fp": hive_auth::short_fp(&a.key_fp),
                "added_at": a.added_at,
            })
        })
        .collect();

    Json(serde_json::json!({
        "ok": true,
        "enrolled": true,
        "is_ca": is_ca,
        "cluster_id": ring.payload.cluster_id,
        "cluster_fp": hive_auth::short_fp(&ring.payload.cluster_fp),
        "ring_epoch": ring.payload.epoch,
        "admins": admins,
        "crl_rev": crl.payload.rev,
        "revoked_nodes": crl.payload.revoked_nodes,
        "local_cert": {
            "node_id": local_cert.node_id,
            "role": local_cert.role.as_str(),
            "serial": local_cert.serial,
            "tags": local_cert.tags,
            "key_fp": local_fp,
        },
        "issued": issued,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct RevokeNodeRequest {
    node_id: String,
}

pub(super) async fn api_hive_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<RevokeNodeRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let node_id = req.node_id.trim().to_owned();
    if node_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "node_id is required" })),
        )
            .into_response();
    }
    let Some(auth_arc) = hive.mesh_shared.admin_authority() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "This host is not an active cluster admin"
            })),
        )
            .into_response();
    };
    let Some(pq_cfg) = hive.mesh_shared.pq_config() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "PQ identity not initialized" })),
        )
            .into_response();
    };
    let store = hive
        .mesh_shared
        .identity_store()
        .unwrap_or_else(hive_auth::IdentityStore::default_store);
    let outcome = {
        let Ok(mut auth) = auth_arc.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        match auth.revoke_node(&node_id).and_then(|o| {
            store.save_admin_authority(&auth)?;
            Ok(o)
        }) {
            Ok(o) => o,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    };
    let ring_updates: Vec<_> = outcome.new_ring.iter().cloned().collect();
    if let Some(relay) = hive.mesh_shared.relay_client() {
        relay.broadcast_trust_sync(&ring_updates, Some(&outcome.crl), None);
    }
    let peers = hive.mesh_shared.topology_snapshot().peers;
    let pq_pool = hive.mesh_shared.pq_pool();
    let crl_push = outcome.crl.clone();
    let ring_push = ring_updates;
    let target_revoked = node_id.clone();
    let pushed = tokio::task::spawn_blocking(move || {
        let mut ok_peers = Vec::new();
        for peer in &peers {
            if !peer.id.eq_ignore_ascii_case(&target_revoked)
                && peer.endpoint.starts_with("anixh://")
            {
                if !ring_push.is_empty() {
                    let _ = anix_hive::mesh_http::push_trust_to_peer(
                        &peer.endpoint,
                        &pq_cfg,
                        Some(&pq_pool),
                        &ring_push,
                    );
                }
                if anix_hive::mesh_http::push_crl_to_peer(
                    &peer.endpoint,
                    &pq_cfg,
                    Some(&pq_pool),
                    &crl_push,
                )
                .is_ok()
                {
                    ok_peers.push(peer.id.clone());
                }
            }
        }
        ok_peers
    })
    .await
    .unwrap_or_default();

    Json(serde_json::json!({
        "ok": true,
        "node_id": node_id,
        "ring_epoch": outcome.new_ring.as_ref().map(|r| r.payload.epoch),
        "crl_rev": outcome.crl.payload.rev,
        "pushed_peers": pushed,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ApplyPolicyRequest {
    rules: Vec<hive_auth::AclRule>,
}

pub(super) async fn api_hive_apply_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ApplyPolicyRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let Some(auth_arc) = hive.mesh_shared.admin_authority() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "This host is not an active cluster admin (run on any admin node)"
            })),
        )
            .into_response();
    };
    let Some(pq_cfg) = hive.mesh_shared.pq_config() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "PQ identity not initialized" })),
        )
            .into_response();
    };
    let store = hive
        .mesh_shared
        .identity_store()
        .unwrap_or_else(hive_auth::IdentityStore::default_store);

    let policy = {
        let Ok(mut auth) = auth_arc.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        match auth.sign_policy(req.rules.clone()).and_then(|p| {
            store.save_admin_authority(&auth)?;
            Ok(p)
        }) {
            Ok(p) => p,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    };
    if let Some(relay) = hive.mesh_shared.relay_client() {
        relay.broadcast_trust_sync(&[], None, Some(&policy));
    }
    // Clear any stale duplicate local rules so SignedPolicy is the single source of truth.
    hive.mesh_shared.set_acl_rules(Vec::new());
    hive.mesh_shared.refresh_effective_acl();

    // Persist updated `[[acl]]` to local `hive.toml` if present so CLI & WebUI stay in sync.
    let cfg_path = anix_hive::resolve_default_config_path();
    if cfg_path.is_file()
        && let Ok(mut cfg) = anix_hive::HiveStackConfig::load(&cfg_path)
    {
        cfg.acl = req.rules;
        let _ = cfg.save(&cfg_path);
    }

    let peers = hive.mesh_shared.topology_snapshot().peers;
    let pq_pool = hive.mesh_shared.pq_pool();
    let pol_push = policy.clone();
    let (pushed, failed) = tokio::task::spawn_blocking(move || {
        let mut ok_peers = Vec::new();
        let mut err_peers = Vec::new();
        for peer in &peers {
            if peer.endpoint.starts_with("anixh://") {
                match anix_hive::mesh_http::push_policy_to_peer(
                    &peer.endpoint,
                    &pq_cfg,
                    Some(&pq_pool),
                    &pol_push,
                ) {
                    Ok(()) => ok_peers.push(peer.id.clone()),
                    Err(e) => err_peers.push(format!("{}: {e}", peer.id)),
                }
            }
        }
        (ok_peers, err_peers)
    })
    .await
    .unwrap_or_default();

    Json(serde_json::json!({
        "ok": true,
        "policy_rev": policy.payload.rev,
        "rules": policy.payload.rules,
        "pushed_peers": pushed,
        "failed_peers": failed,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct HiveExecRequest {
    target: String,
    cmd: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_exec_timeout")]
    timeout_sec: u64,
    #[serde(default)]
    shell: Option<String>,
}

pub(super) fn default_exec_timeout() -> u64 {
    60
}

pub(super) async fn api_hive_exec(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveExecRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "Hive Mesh is not active" })),
        )
            .into_response();
    };
    let peer_id = req
        .target
        .trim()
        .strip_prefix("peer://")
        .or_else(|| req.target.trim().strip_prefix("cap://exec."))
        .unwrap_or(req.target.trim())
        .to_ascii_lowercase();
    if peer_id.is_empty() || req.cmd.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "target and cmd are required" })),
        )
            .into_response();
    }
    let timeout_sec = req.timeout_sec.clamp(1, 300);
    let payload = serde_json::json!({
        "cmd": req.cmd,
        "cwd": req.cwd,
        "timeout_sec": timeout_sec,
        "shell": req.shell,
    })
    .to_string();
    let gateway = hive.gateway_inbox.clone();
    let wakeup = Arc::clone(&hive.mesh_shared.wakeup);
    let cap_uri = format!("cap://exec.{peer_id}");
    let wait_sec = timeout_sec.saturating_add(15);

    match tokio::task::spawn_blocking(move || {
        anix_hive::cli::send_via_gateway_with_wakeup(
            &gateway,
            &cap_uri,
            &payload,
            true,
            wait_sec,
            Some("anix-web"),
            Some(wakeup.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((code, body))) => {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
                Json(parsed).into_response()
            } else {
                Json(serde_json::json!({
                    "ok": code == 0,
                    "node_id": peer_id,
                    "exit_code": code,
                    "stdout": if code == 0 { body.clone() } else { String::new() },
                    "stderr": if code != 0 { body } else { String::new() },
                    "timed_out": false,
                    "duration_ms": 0,
                }))
                .into_response()
            }
        }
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

pub(super) struct DropCancelGuard(Arc<AtomicBool>);

impl Drop for DropCancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) async fn api_hive_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MeshQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let Some(ref hive) = state.hive else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Hive Mesh is not active on this host"
            })),
        )
            .into_response();
    };

    let shared = Arc::clone(&hive.mesh_shared);
    let entry = q.entry;
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(16);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);

    tokio::spawn(async move {
        let mut local_rx = shared.sse_tx.subscribe();
        let (remote_tx, mut remote_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watched_addrs: BTreeSet<String> = BTreeSet::new();
        let local_adv_norm = anix_hive::normalize_host_port(&shared.advertise()).ok();

        let spawn_remote_watchers =
            |view: &anix_hive::GlobalMeshView,
             watched: &mut BTreeSet<String>,
             rtx: &tokio::sync::mpsc::UnboundedSender<()>,
             tok: Option<String>,
             pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
             stop_flag: &Arc<AtomicBool>| {
                for node in &view.nodes {
                    if node.kind != "gateway" || node.is_local {
                        continue;
                    }
                    let Some(ref adv) = node.advertise else {
                        continue;
                    };
                    let Ok(addr) = anix_hive::normalize_host_port(adv) else {
                        continue;
                    };
                    if local_adv_norm.as_deref() == Some(addr.as_str()) {
                        continue;
                    }
                    if !watched.insert(addr.clone()) {
                        continue;
                    }
                    let rtx = rtx.clone();
                    let tok = tok.clone();
                    let pq_cfg = pq_cfg.clone();
                    let stop_flag = Arc::clone(stop_flag);
                    std::thread::spawn(move || {
                        let mut connected_once = false;
                        while !stop_flag.load(Ordering::Relaxed) {
                            let mut skip_first = !connected_once;
                            let res = anix_hive::subscribe_upstream_sse_pq(
                                &addr,
                                tok.as_deref(),
                                pq_cfg.as_deref(),
                                || {
                                    if stop_flag.load(Ordering::Relaxed) {
                                        return false;
                                    }
                                    connected_once = true;
                                    if skip_first {
                                        skip_first = false;
                                        return true;
                                    }
                                    rtx.send(()).is_ok()
                                },
                            );
                            if stop_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            let _ = rtx.send(());
                            let wait = if res.is_ok() {
                                Duration::from_secs(1)
                            } else {
                                Duration::from_secs(4)
                            };
                            std::thread::sleep(wait);
                        }
                    });
                }
            };

        let mut last_payload = String::new();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let _ = heartbeat.tick().await;

        let mut first = true;
        while !cancel_bg.load(Ordering::Relaxed) {
            if !first {
                tokio::select! {
                    _ = tx.closed() => break,
                    res = local_rx.recv() => {
                        if matches!(res, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        while local_rx.try_recv().is_ok() {}
                        while remote_rx.try_recv().is_ok() {}
                    }
                    maybe = remote_rx.recv() => {
                        if maybe.is_none() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        while local_rx.try_recv().is_ok() {}
                        while remote_rx.try_recv().is_ok() {}
                    }
                    _ = heartbeat.tick() => {}
                }
            }
            first = false;
            if cancel_bg.load(Ordering::Relaxed) {
                break;
            }
            let s = Arc::clone(&shared);
            let e = entry.clone();
            let Ok(view) = tokio::task::spawn_blocking(move || {
                anix_hive::crawl_mesh_from_shared(&s, e.as_deref())
            })
            .await
            else {
                continue;
            };
            spawn_remote_watchers(
                &view,
                &mut watched_addrs,
                &remote_tx,
                shared.token(),
                shared.pq_config(),
                &cancel_bg,
            );
            if let Ok(json) = serde_json::to_string(&view)
                && json != last_payload
            {
                last_payload = json.clone();
                if tx.send(json).await.is_err() {
                    break;
                }
            }
        }
    });

    let guard = DropCancelGuard(cancel);
    let sse_stream = stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|data| {
            (
                Ok::<SseEvent, Infallible>(SseEvent::default().data(data)),
                (rx, guard),
            )
        })
    });

    Sse::new(sse_stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}
