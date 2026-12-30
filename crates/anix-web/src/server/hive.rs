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

const HIVE_STREAM_IDLE_GRACE: Duration = Duration::from_secs(10);
const HIVE_STREAM_LOCAL_DEBOUNCE: Duration = Duration::from_millis(1500);
const HIVE_STREAM_REMOTE_DEBOUNCE: Duration = Duration::from_millis(1500);
const HIVE_STREAM_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(45);
const HIVE_WATCHER_BACKOFF_INITIAL_SECS: u64 = 4;
const HIVE_WATCHER_BACKOFF_MAX_SECS: u64 = 30;

fn bucket_latency_50ms(ms: f64) -> u64 {
    if !ms.is_finite() || ms <= 0.0 {
        0
    } else {
        (ms / 50.0).round() as u64
    }
}

/// Deterministic deduplication signature for a [`anix_hive::GlobalMeshView`].
///
/// Deliberately ignores `crawled_at_ms`, per-node `uptime_ms`, raw float pheromone decay, and
/// sub-50ms RTT micro-jitter (`ewma_latency_ms` is bucketed at 50ms) so idle mesh crawls never
/// re-broadcast identical 30 KB snapshots, while any real change to node membership, online state,
/// labels, capabilities, edges, inflight counters, errors, or routing `events` triggers an
/// immediate SSE broadcast.
pub(super) fn canonical_mesh_signature(view: &anix_hive::GlobalMeshView) -> String {
    let mut errors = view.errors.clone();
    errors.sort();

    let mut nodes: Vec<serde_json::Value> = view
        .nodes
        .iter()
        .map(|n| {
            let mut caps = n.capabilities.clone();
            caps.sort();
            let mut taints = n.taints.clone();
            taints.sort();
            serde_json::json!({
                "id": n.id,
                "kind": n.kind,
                "online": n.online,
                "is_local": n.is_local,
                "workbench_available": n.workbench_available,
                "relay_connected": n.relay_connected,
                "legacy_health_only": n.legacy_health_only,
                "host_gateway": n.host_gateway,
                "advertise": n.advertise,
                "endpoint": n.endpoint,
                "os": n.os,
                "arch": n.arch,
                "inflight": n.inflight,
                "capabilities": caps,
                "labels": n.labels,
                "taints": taints,
                "cost_tier": n.cost_tier,
                "ewma_latency_bucket_50ms": n.ewma_latency_ms.map(bucket_latency_50ms),
            })
        })
        .collect();
    nodes.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));

    let mut edges: Vec<serde_json::Value> = view
        .edges
        .iter()
        .map(|e| {
            serde_json::json!({
                "from": e.from,
                "to": e.to,
                "kind": e.kind,
                "scheme": e.scheme,
                "is_relay": e.is_relay,
                "dynamic": e.dynamic,
                "enabled": e.enabled,
                "inflight": e.inflight,
                "ewma_latency_bucket_50ms": bucket_latency_50ms(e.ewma_latency_ms),
            })
        })
        .collect();
    edges.sort_by(|a, b| {
        (
            a["from"].as_str(),
            a["to"].as_str(),
            a["kind"].as_str(),
            a["scheme"].as_str(),
        )
            .cmp(&(
                b["from"].as_str(),
                b["to"].as_str(),
                b["kind"].as_str(),
                b["scheme"].as_str(),
            ))
    });

    let events: Vec<serde_json::Value> = view
        .events
        .iter()
        .map(|ev| {
            serde_json::json!({
                "seq": ev.seq,
                "ts_ms": ev.ts_ms,
                "kind": ev.kind,
                "node_id": ev.node_id,
                "target": ev.target,
                "peer_id": ev.peer_id,
                "exit_code": ev.exit_code,
                "detail": ev.detail,
            })
        })
        .collect();

    serde_json::json!({
        "ok": view.ok,
        "entry": view.entry,
        "local_node_id": view.local_node_id,
        "gateways_crawled": view.gateways_crawled,
        "errors": errors,
        "nodes": nodes,
        "edges": edges,
        "events": events,
    })
    .to_string()
}

fn sleep_interruptible(duration: Duration, stop_flag: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop_flag.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(250)));
    }
}

fn spawn_remote_mesh_watchers(
    view: &anix_hive::GlobalMeshView,
    watched: &mut BTreeSet<String>,
    local_adv_norm: Option<&str>,
    rtx: &tokio::sync::mpsc::UnboundedSender<()>,
    tok: Option<String>,
    pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
    stop_flag: &Arc<AtomicBool>,
) {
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
        if local_adv_norm == Some(addr.as_str()) {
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
            let mut backoff_secs = HIVE_WATCHER_BACKOFF_INITIAL_SECS;
            while !stop_flag.load(Ordering::Relaxed) {
                let mut skip_first = !connected_once;
                let mut stream_received_event = false;
                let res = anix_hive::subscribe_upstream_sse_pq(
                    &addr,
                    tok.as_deref(),
                    pq_cfg.as_deref(),
                    || {
                        if stop_flag.load(Ordering::Relaxed) {
                            return false;
                        }
                        stream_received_event = true;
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
                if res.is_ok() || stream_received_event {
                    backoff_secs = HIVE_WATCHER_BACKOFF_INITIAL_SECS;
                    if connected_once {
                        let _ = rtx.send(());
                    }
                    sleep_interruptible(Duration::from_secs(2), &stop_flag);
                } else {
                    if connected_once {
                        connected_once = false;
                        let _ = rtx.send(());
                    }
                    sleep_interruptible(Duration::from_secs(backoff_secs), &stop_flag);
                    backoff_secs = (backoff_secs * 2).min(HIVE_WATCHER_BACKOFF_MAX_SECS);
                }
            }
        });
    }
}

/// Process-wide ref-counted singleton hub for `GET /api/hive/stream` SSE.
///
/// Shares a single mesh crawl loop and a single set of upstream peer watchers across 1..N open
/// browser tabs, immediately delivers the cached latest snapshot to newly connected tabs, and
/// tears down all background tasks + watcher threads after `idle_grace` (default `10s`) once
/// the last subscriber disconnects.
#[derive(Debug)]
pub struct HiveStreamHub {
    broadcast_tx: tokio::sync::broadcast::Sender<String>,
    subscribers: std::sync::atomic::AtomicUsize,
    supervisor_running: AtomicBool,
    wake_supervisor: tokio::sync::Notify,
    idle_grace: Duration,
    /// `(canonical_signature, raw_json)`
    latest_snapshot: std::sync::RwLock<Option<(String, String)>>,
}

impl Default for HiveStreamHub {
    fn default() -> Self {
        Self::new()
    }
}

impl HiveStreamHub {
    pub fn new() -> Self {
        Self::with_idle_grace(HIVE_STREAM_IDLE_GRACE)
    }

    pub fn with_idle_grace(idle_grace: Duration) -> Self {
        let (broadcast_tx, _) = tokio::sync::broadcast::channel(32);
        Self {
            broadcast_tx,
            subscribers: std::sync::atomic::AtomicUsize::new(0),
            supervisor_running: AtomicBool::new(false),
            wake_supervisor: tokio::sync::Notify::new(),
            idle_grace,
            latest_snapshot: std::sync::RwLock::new(None),
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Acquire)
    }

    pub fn is_supervisor_running(&self) -> bool {
        self.supervisor_running.load(Ordering::Acquire)
    }

    pub fn latest_json(&self) -> Option<String> {
        self.latest_snapshot
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|(_, json)| json.clone()))
    }

    /// Deduplicate `view` via [`canonical_mesh_signature`] and broadcast to active SSE clients
    /// ONLY when topology/status/events actually changed.
    pub(super) fn publish_if_changed(&self, view: &anix_hive::GlobalMeshView) -> bool {
        let sig = canonical_mesh_signature(view);
        let Ok(json) = serde_json::to_string(view) else {
            return false;
        };
        let changed = {
            let mut guard = self
                .latest_snapshot
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let same = guard.as_ref().is_some_and(|(prev_sig, _)| prev_sig == &sig);
            if same {
                false
            } else {
                *guard = Some((sig, json.clone()));
                true
            }
        };
        if changed && self.subscribers.load(Ordering::Acquire) > 0 {
            let _ = self.broadcast_tx.send(json);
        }
        changed
    }

    fn clear_cache(&self) {
        if let Ok(mut guard) = self.latest_snapshot.write() {
            *guard = None;
        }
    }

    fn subscribe(
        self: &Arc<Self>,
        shared: Option<Arc<MeshSharedState>>,
    ) -> (
        tokio::sync::broadcast::Receiver<String>,
        HiveStreamSseGuard,
        Option<String>,
    ) {
        let rx = self.broadcast_tx.subscribe();
        let initial = self.latest_json();
        self.subscribers.fetch_add(1, Ordering::AcqRel);
        self.ensure_supervisor_running(shared);
        self.wake_supervisor.notify_one();
        let guard = HiveStreamSseGuard {
            hub: Arc::clone(self),
        };
        (rx, guard, initial)
    }

    fn ensure_supervisor_running(self: &Arc<Self>, shared: Option<Arc<MeshSharedState>>) {
        if self
            .supervisor_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            run_hive_stream_supervisor(hub, shared).await;
        });
    }
}

struct HiveStreamSseGuard {
    hub: Arc<HiveStreamHub>,
}

impl Drop for HiveStreamSseGuard {
    fn drop(&mut self) {
        let prev = self.hub.subscribers.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.hub.wake_supervisor.notify_one();
        }
    }
}

async fn run_hive_stream_supervisor(hub: Arc<HiveStreamHub>, shared: Option<Arc<MeshSharedState>>) {
    loop {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut local_rx = shared.as_ref().map(|s| s.sse_tx.subscribe());
        let (remote_tx, mut remote_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watched_addrs: BTreeSet<String> = BTreeSet::new();
        let local_adv_norm = shared
            .as_ref()
            .and_then(|s| anix_hive::normalize_host_port(&s.advertise()).ok());

        let mut heartbeat = tokio::time::interval(HIVE_STREAM_HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let _ = heartbeat.tick().await;

        let mut need_immediate_crawl = shared.is_some();
        let mut idle_deadline: Option<tokio::time::Instant> = None;

        loop {
            if hub.subscribers.load(Ordering::Acquire) == 0 {
                let deadline = *idle_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + hub.idle_grace);
                let sleep = tokio::time::sleep_until(deadline);
                tokio::pin!(sleep);
                tokio::select! {
                    _ = hub.wake_supervisor.notified() => {
                        if hub.subscribers.load(Ordering::Acquire) > 0 {
                            idle_deadline = None;
                        }
                    }
                    _ = &mut sleep => {
                        if hub.subscribers.load(Ordering::Acquire) == 0 {
                            break;
                        }
                        idle_deadline = None;
                    }
                }
                continue;
            }
            idle_deadline = None;

            let should_crawl = if need_immediate_crawl
                || (shared.is_some() && hub.latest_json().is_none())
            {
                need_immediate_crawl = false;
                true
            } else if let Some(ref mut lrx) = local_rx {
                tokio::select! {
                    _ = hub.wake_supervisor.notified() => false,
                    res = lrx.recv() => {
                        match res {
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                tokio::time::sleep(HIVE_STREAM_LOCAL_DEBOUNCE).await;
                                while lrx.try_recv().is_ok() {}
                                while remote_rx.try_recv().is_ok() {}
                                true
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                local_rx = None;
                                false
                            }
                        }
                    }
                    maybe = remote_rx.recv() => {
                        if maybe.is_none() {
                            false
                        } else {
                            tokio::time::sleep(HIVE_STREAM_REMOTE_DEBOUNCE).await;
                            while lrx.try_recv().is_ok() {}
                            while remote_rx.try_recv().is_ok() {}
                            true
                        }
                    }
                    _ = heartbeat.tick() => true,
                }
            } else {
                tokio::select! {
                    _ = hub.wake_supervisor.notified() => false,
                    _ = heartbeat.tick() => false,
                }
            };

            if !should_crawl || hub.subscribers.load(Ordering::Acquire) == 0 {
                continue;
            }

            let Some(ref s) = shared else {
                continue;
            };
            let s_clone = Arc::clone(s);
            let Ok(view) =
                tokio::task::spawn_blocking(move || anix_hive::crawl_mesh_from_shared(&s_clone, None))
                    .await
            else {
                continue;
            };
            if hub.subscribers.load(Ordering::Acquire) == 0 {
                continue;
            }
            spawn_remote_mesh_watchers(
                &view,
                &mut watched_addrs,
                local_adv_norm.as_deref(),
                &remote_tx,
                s.token(),
                s.pq_config(),
                &stop_flag,
            );
            let _ = hub.publish_if_changed(&view);
        }

        // Zero active subscribers beyond `idle_grace`: stop all watcher threads and release cache.
        stop_flag.store(true, Ordering::Relaxed);
        watched_addrs.clear();
        hub.clear_cache();

        hub.supervisor_running.store(false, Ordering::Release);
        if hub.subscribers.load(Ordering::Acquire) > 0
            && hub
                .supervisor_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            continue;
        }
        break;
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
    let custom_entry = q
        .entry
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    // Default mesh stream (99.9% of browser tabs): share the process-wide singleton `HiveStreamHub`.
    if custom_entry.is_none() {
        let hub = Arc::clone(&state.hive_stream);
        let (rx, guard, initial_json) = hub.subscribe(Some(shared));

        struct HubStreamState {
            initial: Option<String>,
            rx: tokio::sync::broadcast::Receiver<String>,
            hub: Arc<HiveStreamHub>,
            _guard: HiveStreamSseGuard,
        }

        let st = HubStreamState {
            initial: initial_json,
            rx,
            hub,
            _guard: guard,
        };

        let sse_stream = stream::unfold(st, |mut st| async move {
            if let Some(first) = st.initial.take() {
                return Some((
                    Ok::<SseEvent, Infallible>(SseEvent::default().data(first)),
                    st,
                ));
            }
            loop {
                match st.rx.recv().await {
                    Ok(data) => {
                        return Some((
                            Ok::<SseEvent, Infallible>(SseEvent::default().data(data)),
                            st,
                        ));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(latest) = st.hub.latest_json() {
                            return Some((
                                Ok::<SseEvent, Infallible>(SseEvent::default().data(latest)),
                                st,
                            ));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        });

        return Sse::new(sse_stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
    }

    // Explicit custom `?entry=` stream: still uses `canonical_mesh_signature` dedup, 1500ms
    // debounce, 45s heartbeat, and exponential watcher backoff.
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(16);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);

    tokio::spawn(async move {
        let mut local_rx = shared.sse_tx.subscribe();
        let (remote_tx, mut remote_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watched_addrs: BTreeSet<String> = BTreeSet::new();
        let local_adv_norm = anix_hive::normalize_host_port(&shared.advertise()).ok();

        let mut last_sig = String::new();
        let mut heartbeat = tokio::time::interval(HIVE_STREAM_HEARTBEAT_INTERVAL);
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
                        tokio::time::sleep(HIVE_STREAM_LOCAL_DEBOUNCE).await;
                        while local_rx.try_recv().is_ok() {}
                        while remote_rx.try_recv().is_ok() {}
                    }
                    maybe = remote_rx.recv() => {
                        if maybe.is_none() {
                            break;
                        }
                        tokio::time::sleep(HIVE_STREAM_REMOTE_DEBOUNCE).await;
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
            let e = custom_entry.clone();
            let Ok(view) = tokio::task::spawn_blocking(move || {
                anix_hive::crawl_mesh_from_shared(&s, e.as_deref())
            })
            .await
            else {
                continue;
            };
            spawn_remote_mesh_watchers(
                &view,
                &mut watched_addrs,
                local_adv_norm.as_deref(),
                &remote_tx,
                shared.token(),
                shared.pq_config(),
                &cancel_bg,
            );
            let sig = canonical_mesh_signature(&view);
            if sig != last_sig
                && let Ok(json) = serde_json::to_string(&view)
            {
                last_sig = sig;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mesh_view(crawled_at_ms: u64, uptime_ms: u64, rtt_ms: f64) -> anix_hive::GlobalMeshView {
        anix_hive::GlobalMeshView {
            ok: true,
            entry: "anixh://100.64.0.1:19001".to_owned(),
            local_node_id: Some("mb3".to_owned()),
            crawled_at_ms,
            gateways_crawled: 2,
            errors: Vec::new(),
            nodes: vec![anix_hive::MeshNode {
                id: "debian-dev".to_owned(),
                kind: "gateway".to_owned(),
                online: true,
                is_local: false,
                workbench_available: true,
                relay_connected: true,
                legacy_health_only: false,
                host_gateway: Some("debian-dev".to_owned()),
                advertise: Some("anixh://100.64.0.9:19001".to_owned()),
                endpoint: Some("anixh://100.64.0.9:19001".to_owned()),
                os: Some("linux".to_owned()),
                arch: Some("x86_64".to_owned()),
                uptime_ms: Some(uptime_ms),
                inflight: 0,
                capabilities: vec!["exec.debian-dev".to_owned(), "spawn.agent".to_owned()],
                labels: BTreeMap::from([("os".to_owned(), "linux".to_owned())]),
                taints: Vec::new(),
                cost_tier: Some(1),
                successes: 10,
                failures: 0,
                ewma_latency_ms: Some(rtt_ms),
                pheromones: BTreeMap::from([("spawn.agent".to_owned(), 0.91)]),
            }],
            edges: vec![anix_hive::MeshEdge {
                from: "mb3".to_owned(),
                to: "debian-dev".to_owned(),
                kind: "mesh".to_owned(),
                scheme: "http".to_owned(),
                is_relay: false,
                dynamic: true,
                enabled: true,
                inflight: 0,
                ewma_latency_ms: rtt_ms,
                successes: 10,
                failures: 0,
                pheromone_avg: 0.91,
            }],
            events: Vec::new(),
        }
    }

    #[test]
    fn canonical_mesh_signature_ignores_timestamps_uptime_and_sub_50ms_rtt_jitter() {
        let v1 = sample_mesh_view(1_700_000_000_000, 10_000, 12.2);
        let mut v2 = sample_mesh_view(1_700_000_045_000, 55_000, 19.7);
        v2.nodes[0].successes = 999;
        v2.edges[0].pheromone_avg = 0.42;

        // Identical topology despite different crawled_at_ms, uptime_ms, and sub-50ms RTT jitter.
        assert_eq!(canonical_mesh_signature(&v1), canonical_mesh_signature(&v2));

        // Real changes MUST change the signature immediately:
        // 1. Online state flip
        let mut v_offline = v1.clone();
        v_offline.nodes[0].online = false;
        assert_ne!(canonical_mesh_signature(&v1), canonical_mesh_signature(&v_offline));

        // 2. Label/capability change
        let mut v_label = v1.clone();
        v_label.nodes[0].labels.insert("gpu".to_owned(), "rtx".to_owned());
        assert_ne!(canonical_mesh_signature(&v1), canonical_mesh_signature(&v_label));

        // 3. Edge enabled flip
        let mut v_edge = v1.clone();
        v_edge.edges[0].enabled = false;
        assert_ne!(canonical_mesh_signature(&v1), canonical_mesh_signature(&v_edge));

        // 4. Coarse latency jump across 50ms bucket (12ms -> 120ms)
        let mut v_slow = v1.clone();
        v_slow.edges[0].ewma_latency_ms = 120.0;
        assert_ne!(canonical_mesh_signature(&v1), canonical_mesh_signature(&v_slow));

        // 5. New routing event
        let mut v_event = v1.clone();
        v_event.events.push(anix_hive::MeshEvent {
            seq: 1,
            ts_ms: 1_700_000_050_000,
            kind: "route".to_owned(),
            node_id: "mb3".to_owned(),
            target: "cap://exec.debian-dev".to_owned(),
            peer_id: Some("debian-dev".to_owned()),
            exit_code: Some(0),
            detail: "ok".to_owned(),
        });
        assert_ne!(canonical_mesh_signature(&v1), canonical_mesh_signature(&v_event));
    }

    #[tokio::test]
    async fn hive_stream_hub_shares_subscription_dedups_and_reclaims_on_zero_subscribers() {
        let hub = Arc::new(HiveStreamHub::with_idle_grace(Duration::from_millis(60)));
        assert_eq!(hub.subscriber_count(), 0);
        assert!(!hub.is_supervisor_running());

        let (mut rx1, guard1, init1) = hub.subscribe(None);
        assert!(init1.is_none());
        assert_eq!(hub.subscriber_count(), 1);
        assert!(hub.is_supervisor_running());

        // First publish broadcasts to subscriber 1 and caches snapshot.
        let v1 = sample_mesh_view(1_000, 100, 10.0);
        assert!(hub.publish_if_changed(&v1));
        let frame1 = rx1.try_recv().expect("first mesh frame");
        assert!(frame1.contains("\"debian-dev\""));

        // Second subscriber gets the cached snapshot instantaneously (0ms wait!).
        let (mut rx2, guard2, init2) = hub.subscribe(None);
        assert_eq!(hub.subscriber_count(), 2);
        assert_eq!(init2.as_deref(), Some(frame1.as_str()));

        // Re-publishing with only crawled_at_ms / uptime_ms / minor RTT jitter is strictly suppressed!
        let v2_same = sample_mesh_view(9_999, 50_000, 18.0);
        assert!(!hub.publish_if_changed(&v2_same));
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());

        // Meaningful change broadcasts ONCE to both shared subscribers.
        let mut v3_changed = v2_same;
        v3_changed.nodes[0].online = false;
        assert!(hub.publish_if_changed(&v3_changed));
        assert!(rx1.try_recv().is_ok());
        assert!(rx2.try_recv().is_ok());

        // Dropping 1st subscriber keeps supervisor alive; dropping 2nd reclaims after idle_grace.
        drop(guard1);
        assert_eq!(hub.subscriber_count(), 1);
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert!(hub.is_supervisor_running());

        drop(guard2);
        assert_eq!(hub.subscriber_count(), 0);
        tokio::time::sleep(Duration::from_millis(140)).await;
        assert!(!hub.is_supervisor_running());
        assert!(hub.latest_json().is_none());
    }

    #[tokio::test]
    async fn hive_stream_hub_reconnecting_within_idle_grace_when_cache_empty_sees_cold_state() {
        let hub = Arc::new(HiveStreamHub::with_idle_grace(Duration::from_millis(120)));

        // Tab 1 connects and disconnects before the first crawl populated `latest_snapshot`.
        let (_rx1, guard1, init1) = hub.subscribe(None);
        assert!(init1.is_none());
        assert!(hub.is_supervisor_running());
        drop(guard1);
        assert_eq!(hub.subscriber_count(), 0);

        // Within idle_grace, supervisor is still alive and cache is still None.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(hub.is_supervisor_running());
        assert!(hub.latest_json().is_none());

        // Tab 2 reconnects within idle_grace: supervisor stays alive and receives next publish
        // immediately without waiting for the 45s heartbeat.
        let (mut rx2, guard2, init2) = hub.subscribe(None);
        assert!(init2.is_none());
        assert_eq!(hub.subscriber_count(), 1);
        assert!(hub.is_supervisor_running());

        let v = sample_mesh_view(2_000, 200, 15.0);
        assert!(hub.publish_if_changed(&v));
        let frame = rx2.try_recv().expect("tab2 receives immediate cold-crawl publish");
        assert!(frame.contains("\"debian-dev\""));

        drop(guard2);
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!hub.is_supervisor_running());
    }
}
