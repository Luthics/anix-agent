//! Peer-equal Hive Synced Store HTTP APIs and background anti-entropy reconciler.
//!
//! Every node stores its own full copy locally (`workbench_core::peer_store::PeerStore`) and
//! exchanges LWW-Element-Map records over Hive's existing encrypted peer HTTP / Blind-E2E Relay
//! tunnel ONLY for namespaces opted into `PeerStorePolicy::sync_namespaces`.

use super::*;
use workbench_core::peer_store::{
    MergeOutcome, NamespaceDigest, PeerStore, PeerStorePolicy, StoreRecord, validate_namespace,
    validate_record_key,
};

fn local_peer_node_id(state: &AppState) -> String {
    if let Some(ref hive) = state.hive {
        let id = hive.mesh_shared.node_id.trim();
        if !id.is_empty() {
            return id.to_owned();
        }
    }
    "local".to_owned()
}

fn open_peer_store(state: &AppState) -> PeerStore {
    PeerStore::open(state.engine.peer_store_dir())
}

fn online_store_peers(hive: &HiveWebState) -> Vec<String> {
    online_desktop_peer_ids(hive)
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct StoreListQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    include_deleted: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(super) struct StorePolicyUpdateRequest {
    #[serde(default)]
    sync_namespaces: Option<Vec<String>>,
    #[serde(default)]
    ns: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct StoreWriteQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    wf_name: Option<String>,
}

fn source_workflow_from_req(headers: &HeaderMap, q_wf_name: Option<&str>) -> Option<String> {
    headers
        .get("x-anix-wf-name")
        .and_then(|v| v.to_str().ok())
        .or(q_wf_name)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Deserialize)]
pub(super) struct StorePutRecordRequest {
    value: serde_json::Value,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct StoreSyncRequest {
    #[serde(default)]
    ns: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PeerMergePayload {
    ns: String,
    records: Vec<StoreRecord>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(super) struct PeerSyncReport {
    pub peers_checked: usize,
    pub namespaces_synced: usize,
    pub merged_from_peers: usize,
    pub pushed_to_peers: usize,
    pub errors: Vec<String>,
}

/// Push one or more local records for `ns` to all currently online Hive peers (best-effort).
async fn broadcast_store_records(state: AppState, ns: String, records: Vec<StoreRecord>) {
    let Some(ref hive) = state.hive else {
        return;
    };
    if records.is_empty() {
        return;
    }
    let peers = online_store_peers(hive);
    if peers.is_empty() {
        return;
    }
    let body = match serde_json::to_vec(&PeerMergePayload {
        ns: ns.clone(),
        records,
    }) {
        Ok(b) => b,
        Err(_) => return,
    };
    for peer_id in peers {
        let _ = call_internal_json_on_remote_node(
            hive,
            &peer_id,
            "POST",
            "api/store/peer/merge",
            &body,
        )
        .await;
    }
}

/// Run one peer-equal bidirectional anti-entropy pass across all online Hive peers.
pub(super) async fn sync_peer_store_with_peers(
    state: &AppState,
    only_ns: Option<&str>,
) -> PeerSyncReport {
    let mut report = PeerSyncReport::default();
    let Some(ref hive) = state.hive else {
        return report;
    };
    let only_clean = only_ns
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| validate_namespace(s).ok());

    let store_dir = state.engine.peer_store_dir();
    let local_digests = tokio::task::spawn_blocking(move || {
        let store = PeerStore::open(store_dir);
        store
            .sync_digests()
            .into_iter()
            .filter(|d| only_clean.as_ref().is_none_or(|f| &d.ns == f))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();

    if local_digests.is_empty() {
        return report;
    }
    let mut local_by_ns: BTreeMap<String, NamespaceDigest> = local_digests
        .into_iter()
        .map(|d| (d.ns.clone(), d))
        .collect();

    let peers = online_store_peers(hive);
    for peer_id in peers {
        report.peers_checked += 1;
        let digest_bytes = match call_internal_json_on_remote_node(
            hive,
            &peer_id,
            "GET",
            "api/store/peer/digest",
            b"",
        )
        .await
        {
            Ok(b) => b,
            Err(err) => {
                report.errors.push(format!("{peer_id}: {err}"));
                continue;
            }
        };
        let peer_digests: Vec<NamespaceDigest> = match serde_json::from_slice(&digest_bytes) {
            Ok(v) => v,
            Err(_) => continue,
        };

        for peer_dig in peer_digests {
            let Some(local_dig) = local_by_ns.get(&peer_dig.ns).cloned() else {
                continue;
            };
            if peer_dig.checksum == local_dig.checksum {
                continue;
            }

            let ns = peer_dig.ns.clone();
            report.namespaces_synced += 1;

            // 1. Pull peer's records if peer has any records, and merge into local.
            let mut merged_checksum = local_dig.checksum.clone();
            if peer_dig.total_count > 0 {
                let path = format!("api/store/peer/records/{ns}");
                match call_internal_json_on_remote_node(hive, &peer_id, "GET", &path, b"").await {
                    Ok(rec_bytes) => {
                        if let Ok(remote_records) =
                            serde_json::from_slice::<Vec<StoreRecord>>(&rec_bytes)
                        {
                            let ns_c = ns.clone();
                            let sd = state.engine.peer_store_dir();
                            if let Ok(Ok((outcome, applied_records))) =
                                tokio::task::spawn_blocking(move || {
                                    PeerStore::open(sd)
                                        .merge_records_returning_applied(&ns_c, &remote_records)
                                })
                                .await
                            {
                                report.merged_from_peers += outcome.applied;
                                merged_checksum = outcome.checksum;
                                if !applied_records.is_empty() {
                                    let keys: Vec<String> =
                                        applied_records.iter().map(|r| r.key.clone()).collect();
                                    state.cluster_events.notify_store_changed(&ns, &keys);
                                    let st_trig = state.clone();
                                    tokio::task::spawn_blocking(move || {
                                        super::triggers::trigger_store_events_for_records(
                                            Some(&st_trig),
                                            &applied_records,
                                            "peer_sync",
                                            None,
                                        );
                                    });
                                }
                            }
                        }
                    }
                    Err(err) => {
                        report.errors.push(format!("{peer_id}/{ns} pull: {err}"));
                    }
                }
            }

            // 2. If our post-merge state still differs from peer's digest (we had newer/extra keys),
            //    push our full record set for `ns` back to peer so both converge immediately.
            if merged_checksum != peer_dig.checksum {
                let ns_c = ns.clone();
                let sd = state.engine.peer_store_dir();
                let local_records = tokio::task::spawn_blocking(move || {
                    let store = PeerStore::open(sd);
                    store.list_records(&ns_c, true, None)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();

                if !local_records.is_empty()
                    && let Ok(body) = serde_json::to_vec(&PeerMergePayload {
                        ns: ns.clone(),
                        records: local_records,
                    })
                {
                    match call_internal_json_on_remote_node(
                        hive,
                        &peer_id,
                        "POST",
                        "api/store/peer/merge",
                        &body,
                    )
                    .await
                    {
                        Ok(resp_bytes) => {
                            if let Ok(out) = serde_json::from_slice::<MergeOutcome>(&resp_bytes) {
                                report.pushed_to_peers += out.applied;
                            }
                        }
                        Err(err) => {
                            report.errors.push(format!("{peer_id}/{ns} push: {err}"));
                        }
                    }
                }
            }

            // Refresh local digest cache for subsequent peers in the same pass.
            let ns_c = ns.clone();
            let sd = state.engine.peer_store_dir();
            if let Ok(Ok(fresh)) =
                tokio::task::spawn_blocking(move || PeerStore::open(sd).digest_for(&ns_c)).await
            {
                local_by_ns.insert(ns, fresh);
            }
        }
    }

    report
}

pub(super) async fn api_store_list_namespaces(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = local_peer_node_id(&state);
    let hive_active = state.hive.is_some();
    let online_peers = state
        .hive
        .as_ref()
        .map(|h| online_store_peers(h).len())
        .unwrap_or(0);
    let store = open_peer_store(&state);
    match tokio::task::spawn_blocking(move || {
        let policy = store.load_policy();
        let namespaces = store.list_namespaces();
        (policy, namespaces)
    })
    .await
    {
        Ok((policy, namespaces)) => Json(serde_json::json!({
            "ok": true,
            "node_id": node_id,
            "hive_active": hive_active,
            "online_peers": online_peers,
            "sync_namespaces": policy.sync_namespaces,
            "namespaces": namespaces,
        }))
        .into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_update_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<StorePolicyUpdateRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let enabled_ns_for_sync = req
        .ns
        .as_deref()
        .filter(|_| req.enabled == Some(true))
        .map(str::to_owned);

    let store = open_peer_store(&state);
    let saved = tokio::task::spawn_blocking(move || {
        let mut pol = store.load_policy();
        if let Some(list) = req.sync_namespaces {
            pol = PeerStorePolicy::from_explicit_list(list);
        }
        if let (Some(ns), Some(enabled)) = (req.ns.as_deref(), req.enabled) {
            pol.set_synced(ns, enabled)?;
        }
        store.save_policy(&pol)
    })
    .await;

    match saved {
        Ok(Ok(policy)) => {
            if let Some(ns_sync) = enabled_ns_for_sync {
                let st = state.clone();
                tokio::spawn(async move {
                    let _ = sync_peer_store_with_peers(&st, Some(&ns_sync)).await;
                });
            }
            Json(serde_json::json!({
                "ok": true,
                "sync_namespaces": policy.sync_namespaces,
            }))
            .into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_list_records(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ns): Path<String>,
    Query(q): Query<StoreListQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let node_id = local_peer_node_id(&state);
    let include_deleted = q.include_deleted.unwrap_or(false);
    let prefix = q.prefix;
    let store = open_peer_store(&state);
    match tokio::task::spawn_blocking(move || {
        let clean_ns = validate_namespace(&ns)?;
        let policy = store.load_policy();
        let digest = store.digest_for(&clean_ns)?;
        let records = store.list_records(&clean_ns, include_deleted, prefix.as_deref())?;
        Ok::<_, String>((clean_ns, policy.is_synced(&digest.ns), digest, records))
    })
    .await
    {
        Ok(Ok((clean_ns, sync_enabled, digest, records))) => Json(serde_json::json!({
            "ok": true,
            "ns": clean_ns,
            "node_id": node_id,
            "sync_enabled": sync_enabled,
            "digest": digest,
            "records": records,
        }))
        .into_response(),
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_put_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ns, key)): Path<(String, String)>,
    Query(q): Query<StoreWriteQuery>,
    Json(req): Json<StorePutRecordRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let source_wf = source_workflow_from_req(&headers, q.wf_name.as_deref());
    let origin = local_peer_node_id(&state);
    let store = open_peer_store(&state);
    let res = tokio::task::spawn_blocking(move || {
        let rec = store.put_record(&ns, &key, &origin, req.value)?;
        let sync_enabled = store.load_policy().is_synced(&rec.ns);
        Ok::<_, String>((rec, sync_enabled))
    })
    .await;

    match res {
        Ok(Ok((rec, sync_enabled))) => {
            state
                .cluster_events
                .notify_store_changed(&rec.ns, std::slice::from_ref(&rec.key));
            if sync_enabled {
                let st = state.clone();
                let ns_c = rec.ns.clone();
                let rec_c = rec.clone();
                tokio::spawn(async move {
                    broadcast_store_records(st, ns_c, vec![rec_c]).await;
                });
            }
            let trig_rec = rec.clone();
            let st_trig = state.clone();
            tokio::task::spawn_blocking(move || {
                super::triggers::trigger_store_events_for_records(
                    Some(&st_trig),
                    &[trig_rec],
                    "local_put",
                    source_wf.as_deref(),
                );
            });
            Json(serde_json::json!({
                "ok": true,
                "sync_enabled": sync_enabled,
                "record": rec,
            }))
            .into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_delete_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ns, key)): Path<(String, String)>,
    Query(q): Query<StoreWriteQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let source_wf = source_workflow_from_req(&headers, q.wf_name.as_deref());
    let origin = local_peer_node_id(&state);
    let store = open_peer_store(&state);
    let res = tokio::task::spawn_blocking(move || {
        let rec = store.delete_record(&ns, &key, &origin)?;
        let sync_enabled = store.load_policy().is_synced(&rec.ns);
        Ok::<_, String>((rec, sync_enabled))
    })
    .await;

    match res {
        Ok(Ok((rec, sync_enabled))) => {
            state
                .cluster_events
                .notify_store_changed(&rec.ns, std::slice::from_ref(&rec.key));
            if sync_enabled {
                let st = state.clone();
                let ns_c = rec.ns.clone();
                let rec_c = rec.clone();
                tokio::spawn(async move {
                    broadcast_store_records(st, ns_c, vec![rec_c]).await;
                });
            }
            let trig_rec = rec.clone();
            let st_trig = state.clone();
            tokio::task::spawn_blocking(move || {
                super::triggers::trigger_store_events_for_records(
                    Some(&st_trig),
                    &[trig_rec],
                    "local_delete",
                    source_wf.as_deref(),
                );
            });
            Json(serde_json::json!({
                "ok": true,
                "sync_enabled": sync_enabled,
                "record": rec,
            }))
            .into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_sync_now(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    body: Option<Json<StoreSyncRequest>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let only_ns = body.and_then(|Json(r)| r.ns);
    let report = sync_peer_store_with_peers(&state, only_ns.as_deref()).await;
    Json(serde_json::json!({
        "ok": true,
        "report": report,
    }))
    .into_response()
}

// ─────────────────────────────── Peer-to-Peer Anti-Entropy Endpoints ───────────────────────────────

pub(super) async fn api_store_peer_digest(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let store = open_peer_store(&state);
    match tokio::task::spawn_blocking(move || store.sync_digests()).await {
        Ok(digests) => Json(digests).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_peer_records(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ns): Path<String>,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let store = open_peer_store(&state);
    match tokio::task::spawn_blocking(move || {
        let clean_ns = validate_namespace(&ns)?;
        if !store.load_policy().is_synced(&clean_ns) {
            return Err(format!(
                "namespace `{clean_ns}` sync is disabled on this peer"
            ));
        }
        store.list_records(&clean_ns, true, None)
    })
    .await
    {
        Ok(Ok(records)) => Json(records).into_response(),
        Ok(Err(err)) => json_err(StatusCode::FORBIDDEN, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(super) async fn api_store_peer_merge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PeerMergePayload>,
) -> Response {
    if let Err(resp) = require_daemon_peer_caller(&state, &headers) {
        return resp;
    }
    let store = open_peer_store(&state);
    match tokio::task::spawn_blocking(move || {
        let clean_ns = validate_namespace(&req.ns)?;
        if !store.load_policy().is_synced(&clean_ns) {
            let dig = store.digest_for(&clean_ns)?;
            return Ok::<_, String>((
                MergeOutcome {
                    ns: clean_ns,
                    applied: 0,
                    skipped: req.records.len(),
                    total_count: dig.total_count,
                    checksum: dig.checksum,
                },
                Vec::new(),
            ));
        }
        // Validate every key before merging.
        let valid: Vec<StoreRecord> = req
            .records
            .into_iter()
            .filter(|r| validate_record_key(&r.key).is_ok())
            .collect();
        store.merge_records_returning_applied(&clean_ns, &valid)
    })
    .await
    {
        Ok(Ok((outcome, applied_records))) => {
            if !applied_records.is_empty() {
                let keys: Vec<String> = applied_records.iter().map(|r| r.key.clone()).collect();
                state
                    .cluster_events
                    .notify_store_changed(&outcome.ns, &keys);
                let st_trig = state.clone();
                tokio::task::spawn_blocking(move || {
                    super::triggers::trigger_store_events_for_records(
                        Some(&st_trig),
                        &applied_records,
                        "peer_merge",
                        None,
                    );
                });
            }
            Json(outcome).into_response()
        }
        Ok(Err(err)) => json_err(StatusCode::BAD_REQUEST, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// Lightweight background anti-entropy reconciler for Peer-Equal Synced Store namespaces.
pub async fn run_peer_store_autosync_loop(state: AppState, shutdown: Arc<AtomicBool>) {
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(45));
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let _ = sync_peer_store_with_peers(&state, None).await;
        ticker.tick().await;
    }
}
