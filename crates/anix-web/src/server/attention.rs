use workbench_core::attention::AttentionIngestRequest;

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct AttentionSpansQuery {
    token: Option<String>,
    range_days: Option<u32>,
    from: Option<i64>,
    to: Option<i64>,
    /// Optional span cap (`0` = untruncated full read-only export).
    limit: Option<usize>,
}

/// `POST /api/attention/pulse` — ingest real-time WebUI focus heartbeats and/or offline span batches.
pub(super) async fn api_attention_pulse(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<AttentionIngestRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.ingest_attention(req)).await {
        Ok(res) => Json(res).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// `GET /api/attention/spans` — query deduplicated human attention spans and summary metrics.
pub(super) async fn api_attention_spans(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AttentionSpansQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let range_days = q.range_days.filter(|&d| d > 0);
    let from_unix = q.from.filter(|&v| v > 0);
    let to_unix = q.to.filter(|&v| v > 0);
    let max_spans = q.limit;
    let node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || {
        engine.query_attention_report(&node_id, from_unix, to_unix, range_days, max_spans)
    })
    .await
    {
        Ok(report) => Json(report).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// `DELETE /api/attention/spans` — clear all local attention tracking ledger shards.
pub(super) async fn api_attention_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.clear_attention_history()).await {
        Ok(Ok(removed)) => Json(serde_json::json!({
            "ok": true,
            "removed_files": removed,
        }))
        .into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}
