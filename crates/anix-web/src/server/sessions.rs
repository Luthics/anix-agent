use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct UsageStatsQuery {
    token: Option<String>,
    range_days: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) include_external: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    force: Option<bool>,
}

pub(super) async fn api_usage_stats(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<UsageStatsQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let range_days = q.range_days.filter(|&d| d > 0);
    let include_external = q.include_external.unwrap_or(true);
    let force_refresh = q.force.unwrap_or(false);
    let node_id = state
        .hive
        .as_ref()
        .map(|h| h.mesh_shared.node_id.clone())
        .unwrap_or_else(|| "local".to_owned());
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || {
        engine.collect_usage_stats_with_options(
            &node_id,
            range_days,
            include_external,
            force_refresh,
        )
    })
    .await
    {
        Ok(stats) => Json(stats).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_external_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "inspect external sessions") {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.list_external_sessions()).await {
        Ok(list) => Json(list).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct SessionsListQuery {
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    include_archived: Option<bool>,
}

pub(super) fn etag_matches(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|part| {
        let cand = part.trim();
        cand == "*" || cand == expected || cand.strip_prefix("W/") == Some(expected)
    })
}

pub(super) async fn api_list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SessionsListQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let include_archived = q.include_archived.unwrap_or(false);
    let sess_gen = state.engine.sessions_generation();
    let scope_tag = if principal.is_admin() {
        String::new()
    } else {
        format!("-u{}", hive_auth::sha256_hex(principal.canonical_id().as_bytes())[..12].to_owned())
    };
    let etag = if include_archived {
        format!("\"sg-{sess_gen}-all{scope_tag}\"")
    } else {
        // Include a 15-minute bucket so aging subagents (>24h) and dormant human sessions (>48h)
        // transition cleanly into archived status even on idle hosts.
        let bucket = (workbench_core::models::now_unix_secs().max(0) as u64) / 900;
        format!("\"sg-{sess_gen}-hot-{bucket}{scope_tag}\"")
    };
    if etag_matches(&headers, &etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "no-cache".to_owned()),
            ],
        )
            .into_response();
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || {
        let mut list = engine.list_sessions_filtered(include_archived);
        if !principal.is_admin() {
            let bot_store = workbench_core::bots::BotStore::open_default();
            list.retain(|s| can_view_session(&principal, s.source.as_deref(), &bot_store));
        }
        list
    })
    .await
    {
        Ok(list) => {
            let mut resp = Json(list).into_response();
            if let Ok(val) = header::HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, val);
            }
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            );
            resp
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(mut req): Json<CreateSessionRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !principal.is_admin() && req.source.as_deref().map(str::trim).unwrap_or("").is_empty() {
        req.source = Some(format!("principal:{}", principal.canonical_id()));
    }
    match state.engine.create_session(req) {
        Ok(snap) => (StatusCode::CREATED, Json(snap)).into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct SessionGetQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    limit_turns: Option<usize>,
    #[serde(default)]
    limit_items: Option<usize>,
    #[serde(default)]
    slim: Option<String>,
    #[serde(default)]
    view: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct SessionHistoryQuery {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    before_id: Option<String>,
    #[serde(default)]
    limit_turns: Option<usize>,
    #[serde(default)]
    limit_items: Option<usize>,
    #[serde(default)]
    slim: Option<String>,
    #[serde(default)]
    view: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct SendSessionMessageRequest {
    #[serde(default)]
    text: String,
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    media_ids: Vec<String>,
    #[serde(default)]
    from_session: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    notify: bool,
    #[serde(default)]
    hop: u8,
    /// Optional hybrid-wait seconds after delivering prompt (used by MCP `send`).
    #[serde(default)]
    wait_s: Option<u64>,
    /// Delivery mode when the worker is currently busy (`queue` default, `steer` for immediate native steer).
    #[serde(default)]
    delivery: workbench_proto::PromptDelivery,
    /// Optional peer collaboration intent (`request` | `notice` | `reply`).
    #[serde(default)]
    intent: Option<workbench_proto::AgentMessageIntent>,
    /// Optional original peer `message_id` when sending `intent = "reply"`.
    #[serde(default)]
    in_reply_to: Option<String>,
    /// Optional caller-supplied idempotency key (`--message-id`) preventing duplicate turns across
    /// workflow replays, retries, and daemon restarts.
    #[serde(default)]
    message_id: Option<String>,
    /// Optional lightweight client-generated idempotency key (`cm_<random>`) preventing duplicate
    /// human prompt delivery across weak-network HTTP retries and double clicks.
    #[serde(default)]
    client_message_id: Option<String>,
    /// Optional workflow run ID driving this prompt (stamps `PromptOrigin::Workflow` and tags session).
    #[serde(default)]
    workflow_run_id: Option<String>,
    /// Optional workflow step key driving this prompt.
    #[serde(default)]
    workflow_step_key: Option<String>,
    /// Optional client preference for Anix Live UI (`:::ui`) auto-injection on human root sessions.
    #[serde(default)]
    visual_ui: Option<bool>,
    /// When `true` (or when `Accept: text/event-stream` is sent), stream live SSE events
    /// (`accepted` / `started` / `delta` / `tool` / `approval_required` / `done`) for this turn.
    #[serde(default)]
    stream: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct SteerSessionRequest {
    #[serde(default)]
    worker_id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct CancelQueuedRequest {
    #[serde(default)]
    worker_id: Option<String>,
    message_id: String,
}

pub(super) const MAX_CROSS_SESSION_HOPS: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SendDeliveryReport {
    pub delivery: &'static str,
    pub queued: bool,
    pub target_was_busy: bool,
    pub queued_count: usize,
    pub supports_native_steer: bool,
    pub delivery_note: Option<&'static str>,
}

impl SendDeliveryReport {
    pub(super) fn apply_to_json(&self, obj: &mut serde_json::Map<String, serde_json::Value>) {
        obj.insert("delivery".to_owned(), serde_json::json!(self.delivery));
        obj.insert("queued".to_owned(), serde_json::json!(self.queued));
        obj.insert(
            "target_was_busy".to_owned(),
            serde_json::json!(self.target_was_busy),
        );
        obj.insert(
            "queued_count".to_owned(),
            serde_json::json!(self.queued_count),
        );
        obj.insert(
            "supports_native_steer".to_owned(),
            serde_json::json!(self.supports_native_steer),
        );
        if let Some(note) = self.delivery_note {
            obj.insert("delivery_note".to_owned(), serde_json::json!(note));
        }
    }
}

pub(super) fn build_send_delivery_report(
    requested: workbench_proto::PromptDelivery,
    target_was_busy: bool,
    supports_native_steer: bool,
    waited: bool,
    remaining_queued: usize,
) -> SendDeliveryReport {
    let effective_steer =
        matches!(requested, workbench_proto::PromptDelivery::Steer) && supports_native_steer;
    if !target_was_busy {
        return SendDeliveryReport {
            delivery: "immediate",
            queued: remaining_queued > 0,
            target_was_busy: false,
            queued_count: remaining_queued,
            supports_native_steer,
            delivery_note: None,
        };
    }
    if effective_steer {
        let still_queued = waited && remaining_queued > 0;
        return SendDeliveryReport {
            delivery: "steer",
            queued: still_queued,
            target_was_busy: true,
            queued_count: remaining_queued,
            supports_native_steer: true,
            delivery_note: if still_queued {
                Some(
                    "Target session was busy; native mid-turn steer was requested, but queued prompt(s) are still pending.",
                )
            } else {
                Some(
                    "Target session was busy; delivered mid-turn via native lossless steering without cancelling the active turn.",
                )
            },
        };
    }
    let still_queued = if waited { remaining_queued > 0 } else { true };
    let note = if still_queued {
        if supports_native_steer {
            Some(
                "Target session was busy; your message is QUEUED behind the active turn and has NOT been seen yet. Pass `steer: true` (or `--steer`) to inject mid-turn without cancelling.",
            )
        } else {
            Some(
                "Target session was busy and does not support native mid-turn steering; your message is QUEUED behind the active turn and will run only after the current turn finishes.",
            )
        }
    } else {
        None
    };
    SendDeliveryReport {
        delivery: "queued",
        queued: still_queued,
        target_was_busy: true,
        queued_count: remaining_queued,
        supports_native_steer,
        delivery_note: note,
    }
}

pub(super) async fn api_get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SessionGetQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let engine = state.engine.clone();
    let view = workbench_proto::TimelineView::parse_opt(q.view.as_deref());
    let opts = SnapshotOptions {
        limit_turns: if view == workbench_proto::TimelineView::BotPure {
            None
        } else {
            q.limit_turns
        },
        limit_items: if view == workbench_proto::TimelineView::BotPure {
            q.limit_items
                .or(Some(workbench_proto::DEFAULT_BOT_PURE_LIMIT_ITEMS))
        } else {
            q.limit_items
        },
        slim: parse_bool_param(q.slim.as_deref()),
        view,
    };
    match tokio::task::spawn_blocking(move || engine.open_or_get_session_with_options(&id, opts))
        .await
    {
        Ok(Ok(snap)) => {
            if !principal.is_admin() {
                let bot_store = workbench_core::bots::BotStore::open_default();
                if !can_view_session(&principal, snap.source.as_deref(), &bot_store) {
                    return json_err(StatusCode::NOT_FOUND, "session not found");
                }
            }
            Json(snap).into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_session_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SessionHistoryQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let engine = state.engine.clone();
    let view = workbench_proto::TimelineView::parse_opt(q.view.as_deref());
    let opts = SnapshotOptions {
        limit_turns: if view == workbench_proto::TimelineView::BotPure {
            None
        } else {
            q.limit_turns.or(Some(15))
        },
        limit_items: if view == workbench_proto::TimelineView::BotPure {
            q.limit_items
                .or(Some(workbench_proto::DEFAULT_BOT_PURE_LIMIT_ITEMS))
        } else {
            q.limit_items.or(Some(120))
        },
        slim: q.slim.as_deref().is_none_or(|v| parse_bool_param(Some(v))),
        view,
    };
    let before_id = q.before_id;
    match tokio::task::spawn_blocking(move || {
        engine.get_session_history(&id, before_id.as_deref(), opts)
    })
    .await
    {
        Ok(Ok(page)) => Json(page).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_session_timeline_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, item_id)): Path<(String, String)>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_session_timeline_item(&id, &item_id)).await
    {
        Ok(Ok(item)) => Json(item).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_mark_session_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.mark_session_read(&id)).await {
        Ok(Ok(changed)) => {
            Json(serde_json::json!({ "ok": true, "changed": changed })).into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_mark_session_unread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.mark_session_unread(&id)).await {
        Ok(Ok(changed)) => {
            Json(serde_json::json!({ "ok": true, "changed": changed })).into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ForkSessionApiRequest {
    #[serde(default)]
    leaf_id: Option<u64>,
    #[serde(default)]
    title: Option<String>,
}

pub(super) async fn api_fork_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<ForkSessionApiRequest>>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || {
        engine.fork_session(&id, req.leaf_id, req.title.as_deref())
    })
    .await
    {
        Ok(Ok(snap)) => Json(snap).into_response(),
        Ok(Err(msg)) => {
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(serde_json::json!({ "error": msg }))).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_send_session_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<SendSessionMessageRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let text = req.text.trim();
    if text.is_empty() && req.media_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "message text must not be empty" })),
        )
            .into_response();
    }
    if req.hop >= MAX_CROSS_SESSION_HOPS {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!(
                    "cross-session hop limit reached (hop={} >= max {}); refusing to create an agent loop",
                    req.hop, MAX_CROSS_SESSION_HOPS
                )
            })),
        )
            .into_response();
    }

    if req.notify {
        let from_label = req
            .from_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local-session");
        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Message for session `{id}`"));
        if let Some(ref hive) = state.hive {
            let payload = anix_hive::notifications::NotifyPayload {
                title,
                body: format!("[from session: {from_label} -> target session: {id}]\n{text}"),
                severity: "info".to_owned(),
                level: "ambient".to_owned(),
                bot_id: None,
                request_id: None,
            };
            let rec = anix_hive::notifications::NotificationRecord::from_caller(
                &hive_auth::VerifiedCaller::LocalAdmin,
                payload,
            );
            let stored = hive.mesh_shared.notifications().push(rec);
            if let Ok(ev) = serde_json::to_string(&serde_json::json!({
                "event": "notification",
                "notification": stored,
            })) {
                hive.mesh_shared.broadcast_sse_json(ev);
            }
            return Json(serde_json::json!({
                "ok": true,
                "mode": "notify",
                "session_id": id,
                "notification_id": stored.id,
            }))
            .into_response();
        }
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "local Hive notification inbox is unavailable on this daemon"
            })),
        )
            .into_response();
    }

    let target_sid = id.clone();
    let worker_id_probe = req.worker_id.clone();
    let pre = {
        let eng = state.engine.clone();
        let sid_q = target_sid.clone();
        let wid_q = worker_id_probe.clone();
        tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid_q, wid_q.as_deref()))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    };

    let clean_in_reply_to = req
        .in_reply_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let requested_intent = match req.intent {
        Some(i) => Some(i),
        None if clean_in_reply_to.is_some() => Some(workbench_proto::AgentMessageIntent::Reply),
        None => None,
    };
    let effective_intent = if pre.is_delegated && requested_intent.is_some() {
        // Delegated subagents run with `--no-mcp` and report via parent-owned wakeups; never
        // attach peer `anix.send` reply instructions to messages entering a delegated child.
        Some(workbench_proto::AgentMessageIntent::DelegatedTask)
    } else {
        requested_intent
    };
    let is_peer_protocol = matches!(
        effective_intent,
        Some(
            workbench_proto::AgentMessageIntent::Request
                | workbench_proto::AgentMessageIntent::Notice
                | workbench_proto::AgentMessageIntent::Reply
        )
    );
    let caller_message_id = req
        .message_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let client_message_id = req
        .client_message_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128 && !s.contains(['\r', '\n']))
        .map(str::to_owned);
    let wf_run_id = req
        .workflow_run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let wf_step_key = req
        .workflow_step_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let issued_message_id = caller_message_id.clone().or_else(|| {
        is_peer_protocol.then(|| {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            format!("pm_{}", &raw[..12])
        })
    });

    let prompt_origin = if let Some(ref run_id) = wf_run_id {
        link_workflow_session(Some(run_id), &target_sid);
        workbench_proto::PromptOrigin::Workflow {
            run_id: run_id.clone(),
            step: wf_step_key.clone().unwrap_or_default(),
        }
    } else {
        resolve_send_prompt_origin(
            &state,
            &headers,
            req.from_session.as_deref(),
            req.hop,
            effective_intent,
            issued_message_id.clone(),
            clean_in_reply_to.clone(),
        )
    };

    if let workbench_proto::PromptOrigin::Agent {
        ref node_id,
        ref session_id,
        intent,
        ..
    } = prompt_origin
    {
        let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
        let is_same_node = node_id.as_deref().is_none_or(|n| {
            n.is_empty() || n.eq_ignore_ascii_case("local") || local_node == Some(n)
        });
        if is_same_node && session_id.as_deref() == Some(target_sid.as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": "cannot send an agent message to the same session"
                })),
            )
                .into_response();
        }
        if !pre.is_delegated
            && intent == Some(workbench_proto::AgentMessageIntent::Request)
            && session_id.is_none()
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": "cannot send `intent=request` without an identifiable sender session (pass `intent=notice` for one-way notifications)"
                })),
            )
                .into_response();
        }
        let sender_key = match (node_id.as_deref(), session_id.as_deref()) {
            (Some(n), Some(s)) => format!("{n}:{s}"),
            (Some(n), None) => format!("{n}:*"),
            (None, Some(s)) => format!("local:{s}"),
            (None, None) => "local:*".to_owned(),
        };
        let guard_outcome = state
            .peer_guard
            .lock()
            .map(|mut g| {
                g.check_and_record(
                    &sender_key,
                    &target_sid,
                    intent,
                    clean_in_reply_to.as_deref(),
                    text,
                    Instant::now(),
                )
            })
            .unwrap_or(PeerGuardOutcome::Allow);
        match guard_outcome {
            PeerGuardOutcome::Allow => {}
            PeerGuardOutcome::DuplicateReply => {
                return Json(serde_json::json!({
                    "ok": true,
                    "id": target_sid,
                    "session_id": target_sid,
                    "mode": "prompt",
                    "status": "duplicate_reply",
                    "duplicate_reply": true,
                    "in_reply_to": clean_in_reply_to,
                }))
                .into_response();
            }
            PeerGuardOutcome::RateLimited(err) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": err,
                    })),
                )
                    .into_response();
            }
        }
    }

    let next_hop = match &prompt_origin {
        workbench_proto::PromptOrigin::Agent { hop, .. } => *hop,
        _ => 0,
    };
    let clean_text = text.to_owned();

    let engine = state.engine.clone();
    let requested_delivery = req.delivery;
    let stream_sse = wants_sse_stream(req.stream, &headers);
    let wait_s = req.wait_s.filter(|&s| s > 0).map(|s| s.clamp(1, 1800));
    let target_was_busy = pre.is_busy;
    let pre_supports_native_steer = pre.supports_native_steer;
    let initial_turns = pre.turns;
    let pre_leaf_id = pre.leaf_id;
    let caller_is_parent = is_true_parent_owner(
        &state,
        &headers,
        req.from_session.as_deref(),
        pre.parent_node.as_deref(),
        pre.parent_session_id.as_deref(),
    );

    // Handle optional caller-supplied `--message-id` idempotent delivery & in-flight attach.
    let mut idempotent_attach_rec: Option<workbench_core::session::MessageDedupRecord> = None;
    let mut active_dedup_rec: Option<workbench_core::session::MessageDedupRecord> = None;
    if let Some(ref mid) = caller_message_id {
        let eng_dedup = state.engine.clone();
        let sid_dedup = target_sid.clone();
        let mid_dedup = mid.clone();
        let txt_dedup = clean_text.clone();
        let run_dedup = wf_run_id.clone();
        let step_dedup = wf_step_key.clone();
        match tokio::task::spawn_blocking(move || {
            eng_dedup.begin_idempotent_message(
                &sid_dedup,
                &mid_dedup,
                &txt_dedup,
                run_dedup.as_deref(),
                step_dedup.as_deref(),
            )
        })
        .await
        {
            Ok(Ok(workbench_host::IdempotentMessageBegin::Conflict(err))) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({ "ok": false, "error": err })),
                )
                    .into_response();
            }
            Ok(Ok(workbench_host::IdempotentMessageBegin::Replay(rec))) => {
                let exit = rec
                    .exit_code
                    .unwrap_or_else(|| if rec.status == "error" { 1 } else { 0 });
                let payload = serde_json::json!({
                    "ok": true,
                    "id": target_sid,
                    "session_id": target_sid,
                    "mode": "prompt",
                    "status": rec.status,
                    "exit": exit,
                    "last_exit_code": exit,
                    "final_text": rec.final_text,
                    "summary": rec.final_text,
                    "leaf_id_before": rec.leaf_id_before,
                    "leaf_id_after": rec.leaf_id_after,
                    "usage": rec.usage,
                    "message_id": rec.message_id,
                    "idempotent_replay": true,
                    "workflow_run_id": rec.workflow_run_id,
                    "workflow_step_key": rec.workflow_step_key,
                });
                if stream_sse {
                    return build_single_sse_event_response("done", payload);
                }
                return Json(payload).into_response();
            }
            Ok(Ok(workbench_host::IdempotentMessageBegin::AttachInflight(rec))) => {
                idempotent_attach_rec = Some(rec);
            }
            Ok(Ok(workbench_host::IdempotentMessageBegin::Proceed(rec))) => {
                active_dedup_rec = Some(rec);
            }
            Ok(Err(err)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err })),
                )
                    .into_response();
            }
            Err(err) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
            }
        }
    }

    let mut rx = (stream_sse || wait_s.is_some()).then(|| state.engine.subscribe_events());

    if let Some(attach_rec) = idempotent_attach_rec {
        if stream_sse && let Some(event_rx) = rx.take() {
            let wid_sse = worker_id_probe.clone().unwrap_or_else(|| "main".to_owned());
            let still_queued = pre
                .queued_message_ids
                .iter()
                .any(|q| q == &attach_rec.message_id);
            return build_send_sse_response(SendSseParams {
                state: state.clone(),
                session_id: target_sid.clone(),
                worker_id: wid_sse,
                tracked_message_id: attach_rec.message_id.clone(),
                issued_message_id: Some(attach_rec.message_id.clone()),
                initially_queued: still_queued,
                target_was_busy,
                requested_delivery,
                effective_intent,
                next_hop,
                pre: pre.clone(),
                active_dedup_rec: Some(attach_rec),
                caller_is_parent,
                timeout: resolve_sse_timeout(wait_s),
                event_rx,
                idempotent_attached: true,
            });
        }
        if let (Some(secs), Some(ref mut event_rx)) = (wait_s, rx.as_mut()) {
            let _waiter =
                caller_is_parent.then(|| WaiterGuard::enter(&state.active_waiters, &target_sid));
            let wid_wait = worker_id_probe.as_deref().unwrap_or("main");
            let still_queued = pre
                .queued_message_ids
                .iter()
                .any(|q| q == &attach_rec.message_id);
            match wait_for_tracked_turn_end(
                &state.engine,
                &target_sid,
                wid_wait,
                event_rx,
                Some(attach_rec.message_id.clone()),
                still_queued,
                false,
                attach_rec.pre_turns,
                pre.completion_seq,
                Duration::from_secs(secs),
            )
            .await
            {
                Ok(wait_res) => {
                    let mut snap = wait_res.snap;
                    let eng_fin = state.engine.clone();
                    let sid_fin = target_sid.clone();
                    let mid_fin = attach_rec.message_id.clone();
                    let snap_fin = snap.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        eng_fin.finish_idempotent_message(&sid_fin, &mid_fin, &snap_fin)
                    })
                    .await;
                    let leaf_after = snap.get("leaf_id").and_then(serde_json::Value::as_u64);
                    let exit = snap
                        .get("last_exit_code")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or_else(|| {
                            if snap.get("status").and_then(serde_json::Value::as_str)
                                == Some("error")
                            {
                                1
                            } else {
                                0
                            }
                        });
                    let final_text = snap
                        .get("summary")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    if let Some(obj) = snap.as_object_mut() {
                        obj.insert("ok".to_owned(), serde_json::json!(true));
                        obj.insert("mode".to_owned(), serde_json::json!("prompt"));
                        obj.insert(
                            "message_id".to_owned(),
                            serde_json::json!(attach_rec.message_id),
                        );
                        obj.insert("idempotent_attached".to_owned(), serde_json::json!(true));
                        obj.insert("idempotent_replay".to_owned(), serde_json::json!(false));
                        obj.insert("exit".to_owned(), serde_json::json!(exit));
                        obj.insert("final_text".to_owned(), final_text);
                        obj.insert(
                            "leaf_id_before".to_owned(),
                            serde_json::json!(attach_rec.leaf_id_before),
                        );
                        obj.insert("leaf_id_after".to_owned(), serde_json::json!(leaf_after));
                    }
                    return Json(snap).into_response();
                }
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "ok": false, "error": err })),
                    )
                        .into_response();
                }
            }
        }
        return Json(serde_json::json!({
            "ok": true,
            "id": target_sid,
            "session_id": target_sid,
            "mode": "prompt",
            "status": "running",
            "message_id": attach_rec.message_id,
            "idempotent_attached": true,
            "idempotent_replay": false,
            "leaf_id_before": attach_rec.leaf_id_before,
        }))
        .into_response();
    }

    if prompt_origin.is_human() {
        super::bot_dream_runner::preempt_bot_dream_for_session(&state, &target_sid);
    }

    let bot_refs = resolve_bot_mention_refs(&state, &principal, &clean_text).await;
    let allow_private_bot_refs = principal.is_admin();
    let submission = workbench_host::PromptSubmission {
        session_id: id,
        worker_id: req.worker_id,
        text: clean_text,
        media_ids: req.media_ids,
        local_media: Vec::new(),
        delivery: requested_delivery,
        message_id: client_message_id.clone().or_else(|| caller_message_id.clone()),
        visual_ui: req.visual_ui,
    };
    let origin_for_submit = prompt_origin.clone();
    match tokio::task::spawn_blocking(move || {
        engine.submit_prompt_tracked_with_refs(
            submission,
            origin_for_submit,
            bot_refs,
            allow_private_bot_refs,
        )
    })
    .await
    {
        Ok(Ok(submit_out)) => {
            if submit_out.deduplicated {
                let mut resp = serde_json::Map::new();
                resp.insert("ok".to_owned(), serde_json::json!(true));
                resp.insert("id".to_owned(), serde_json::json!(target_sid));
                resp.insert("session_id".to_owned(), serde_json::json!(target_sid));
                resp.insert("status".to_owned(), serde_json::json!("accepted"));
                resp.insert("mode".to_owned(), serde_json::json!("prompt"));
                resp.insert("deduplicated".to_owned(), serde_json::json!(true));
                resp.insert("message_id".to_owned(), serde_json::json!(submit_out.message_id));
                return Json(serde_json::Value::Object(resp)).into_response();
            }
            if stream_sse && let Some(event_rx) = rx.take() {
                return build_send_sse_response(SendSseParams {
                    state: state.clone(),
                    session_id: target_sid.clone(),
                    worker_id: submit_out.worker_id,
                    tracked_message_id: submit_out.message_id,
                    issued_message_id: issued_message_id.clone(),
                    initially_queued: submit_out.queued,
                    target_was_busy,
                    requested_delivery,
                    effective_intent,
                    next_hop,
                    pre: pre.clone(),
                    active_dedup_rec,
                    caller_is_parent,
                    timeout: resolve_sse_timeout(wait_s),
                    event_rx,
                    idempotent_attached: false,
                });
            }
            if let (Some(secs), Some(ref mut event_rx)) = (wait_s, rx.as_mut()) {
                let _waiter = caller_is_parent
                    .then(|| WaiterGuard::enter(&state.active_waiters, &target_sid));
                match wait_for_tracked_turn_end(
                    &state.engine,
                    &target_sid,
                    &submit_out.worker_id,
                    event_rx,
                    Some(submit_out.message_id),
                    submit_out.queued,
                    true,
                    initial_turns,
                    pre.completion_seq,
                    Duration::from_secs(secs),
                )
                .await
                {
                    Ok(wait_res) => {
                        let mut snap = wait_res.snap;
                        if caller_is_parent {
                            record_delivered_completion_wakeup(
                                &state.delivered_wakeup_keys,
                                &target_sid,
                                &snap,
                            );
                        }
                        let mut effective_pre = pre.clone();
                        effective_pre.completion_seq = effective_pre
                            .completion_seq
                            .max(wait_res.baseline_completion_seq);
                        strip_stale_summary_if_not_fresh(&mut snap, &effective_pre);
                        if let Some(ref rec) = active_dedup_rec {
                            let eng_fin = state.engine.clone();
                            let sid_fin = target_sid.clone();
                            let mid_fin = rec.message_id.clone();
                            let snap_fin = snap.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                eng_fin.finish_idempotent_message(&sid_fin, &mid_fin, &snap_fin)
                            })
                            .await;
                        }
                        let remaining_queued = snap
                            .get("queued_count")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0) as usize;
                        let supports_native_steer = snap
                            .get("supports_native_steer")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(pre_supports_native_steer);
                        let report = build_send_delivery_report(
                            requested_delivery,
                            target_was_busy,
                            supports_native_steer,
                            true,
                            remaining_queued,
                        );
                        let leaf_after = snap.get("leaf_id").and_then(serde_json::Value::as_u64);
                        let exit = snap
                            .get("last_exit_code")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or_else(|| {
                                if snap.get("status").and_then(serde_json::Value::as_str)
                                    == Some("error")
                                {
                                    1
                                } else {
                                    0
                                }
                            });
                        let final_text = snap
                            .get("summary")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(obj) = snap.as_object_mut() {
                            obj.insert("ok".to_owned(), serde_json::json!(true));
                            obj.insert("mode".to_owned(), serde_json::json!("prompt"));
                            obj.insert("hop".to_owned(), serde_json::json!(next_hop));
                            obj.insert("exit".to_owned(), serde_json::json!(exit));
                            obj.insert("final_text".to_owned(), final_text);
                            obj.insert("leaf_id_before".to_owned(), serde_json::json!(pre_leaf_id));
                            obj.insert("leaf_id_after".to_owned(), serde_json::json!(leaf_after));
                            if let Some(ref mid) = issued_message_id {
                                obj.insert("message_id".to_owned(), serde_json::json!(mid));
                            }
                            if active_dedup_rec.is_some() {
                                obj.insert(
                                    "idempotent_replay".to_owned(),
                                    serde_json::json!(false),
                                );
                            }
                            if let Some(it) = effective_intent {
                                obj.insert("intent".to_owned(), serde_json::json!(it.as_str()));
                            }
                            report.apply_to_json(obj);
                        }
                        return Json(snap).into_response();
                    }
                    Err(err) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "ok": false, "error": err })),
                        )
                            .into_response();
                    }
                }
            }
            let (post_supports_native_steer, post_queued) = {
                let eng = state.engine.clone();
                let sid_q = target_sid.clone();
                let wid_q = worker_id_probe;
                tokio::task::spawn_blocking(move || {
                    eng.session_delivery_state(&sid_q, wid_q.as_deref())
                })
                .await
                .ok()
                .flatten()
                .map(|p| (p.supports_native_steer, p.queued_count))
                .unwrap_or((pre_supports_native_steer, usize::from(target_was_busy)))
            };
            let report = build_send_delivery_report(
                requested_delivery,
                target_was_busy,
                post_supports_native_steer,
                false,
                post_queued,
            );
            let mut resp = serde_json::Map::new();
            resp.insert("ok".to_owned(), serde_json::json!(true));
            resp.insert("id".to_owned(), serde_json::json!(target_sid));
            resp.insert("session_id".to_owned(), serde_json::json!(target_sid));
            resp.insert("status".to_owned(), serde_json::json!("accepted"));
            resp.insert("mode".to_owned(), serde_json::json!("prompt"));
            resp.insert("hop".to_owned(), serde_json::json!(next_hop));
            resp.insert("deduplicated".to_owned(), serde_json::json!(false));
            resp.insert("leaf_id_before".to_owned(), serde_json::json!(pre_leaf_id));
            if let Some(ref mid) = issued_message_id {
                resp.insert("message_id".to_owned(), serde_json::json!(mid));
            }
            if active_dedup_rec.is_some() {
                resp.insert("idempotent_replay".to_owned(), serde_json::json!(false));
            }
            if let Some(it) = effective_intent {
                resp.insert("intent".to_owned(), serde_json::json!(it.as_str()));
            }
            report.apply_to_json(&mut resp);
            Json(serde_json::Value::Object(resp)).into_response()
        }
        Ok(Err(msg)) => {
            if let Some(ref rec) = active_dedup_rec {
                let eng_rb = state.engine.clone();
                let sid_rb = target_sid.clone();
                let mid_rb = rec.message_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    eng_rb.cancel_begin_idempotent_message(&sid_rb, &mid_rb)
                })
                .await;
            }
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": msg })),
            )
                .into_response()
        }
        Err(err) => {
            if let Some(ref rec) = active_dedup_rec {
                let eng_rb = state.engine.clone();
                let sid_rb = target_sid.clone();
                let mid_rb = rec.message_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    eng_rb.cancel_begin_idempotent_message(&sid_rb, &mid_rb)
                })
                .await;
            }
            (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
        }
    }
}

pub(super) async fn api_steer_session_queued(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: Option<Json<SteerSessionRequest>>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let engine = state.engine.clone();
    let sid = id.clone();
    let cmd = ClientCommand::SteerQueued {
        session_id: id,
        worker_id: req.worker_id,
        message_id: req.message_id,
    };
    match tokio::task::spawn_blocking(move || engine.execute_command(cmd)).await {
        Ok(Ok(_)) => Json(serde_json::json!({
            "ok": true,
            "session_id": sid,
        }))
        .into_response(),
        Ok(Err(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_cancel_session_queued(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<CancelQueuedRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    if req.message_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "message_id must not be empty" })),
        )
            .into_response();
    }
    let engine = state.engine.clone();
    let sid = id.clone();
    let cmd = ClientCommand::CancelQueued {
        session_id: id,
        worker_id: req.worker_id,
        message_id: req.message_id,
    };
    match tokio::task::spawn_blocking(move || engine.execute_command(cmd)).await {
        Ok(Ok(_)) => Json(serde_json::json!({
            "ok": true,
            "session_id": sid,
        }))
        .into_response(),
        Ok(Err(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

/// Remove stale `summary` / `summary_id` from a synchronous `send` response whenever the target
/// is still running, waiting on approval, or did not produce a newer assistant reply than before
/// our prompt was submitted.
pub(super) fn strip_stale_summary_if_not_fresh(
    snap: &mut serde_json::Value,
    pre: &workbench_host::SessionDeliveryProbe,
) {
    let status = snap
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("running");
    let has_apr = snap
        .get("has_pending_approval")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let new_reply_seq = snap
        .get("reply_seq")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let new_completion_seq = snap
        .get("completion_seq")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let new_summary_id = snap.get("summary_id").and_then(serde_json::Value::as_str);
    let produced_fresh_reply = status != "running"
        && !has_apr
        && (new_reply_seq > pre.reply_seq
            || new_completion_seq > pre.completion_seq
            || (new_summary_id.is_some() && new_summary_id != pre.last_summary_id.as_deref()));
    if !produced_fresh_reply && let Some(obj) = snap.as_object_mut() {
        obj.remove("summary");
        obj.remove("final_text");
        obj.remove("summary_id");
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ApproveSessionApiRequest {
    pub(super) approval_id: String,
    pub(super) action: String,
    #[serde(default)]
    pub(super) reason: Option<String>,
    #[serde(default)]
    pub(super) cmd: Option<String>,
}

pub(super) fn parse_approval_decision(
    req: &ApproveSessionApiRequest,
) -> Result<workbench_proto::ApprovalDecision, String> {
    let reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match req.action.trim().to_ascii_lowercase().as_str() {
        "allow_once" | "allow" | "approve" => Ok(workbench_proto::ApprovalDecision::AllowOnce),
        "allow_always_session" | "allow_session" => {
            Ok(workbench_proto::ApprovalDecision::AllowAlwaysSession)
        }
        "allow_always_persistent" | "allow_always" => {
            Ok(workbench_proto::ApprovalDecision::AllowAlwaysPersistent)
        }
        "deny" | "reject" => Ok(workbench_proto::ApprovalDecision::Deny { reason }),
        "abort" => Ok(workbench_proto::ApprovalDecision::Abort { reason }),
        "edit" => {
            let cmd = req
                .cmd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`cmd` is required when `action` is `edit`".to_owned())?;
            Ok(workbench_proto::ApprovalDecision::Edit {
                cmd: cmd.to_owned(),
            })
        }
        other => Err(format!(
            "unknown approval action `{other}` (expected allow_once|allow_always_session|allow_always_persistent|deny|edit|abort)"
        )),
    }
}

pub(super) async fn api_session_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ApproveSessionApiRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !principal.is_local_owner() {
        let bot_store = workbench_core::bots::BotStore::open_default();
        let sess_source = resolve_session_source(&state.engine, &id, &bot_store);
        if !can_approve_session(&principal, sess_source.as_deref(), &bot_store) {
            return json_err(
                StatusCode::FORBIDDEN,
                format!(
                    "principal `{}` is not authorized to approve tool actions for session `{id}`",
                    principal.canonical_id()
                ),
            );
        }
    }
    let approval_id = req.approval_id.trim().to_owned();
    if approval_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "`approval_id` must not be empty" })),
        )
            .into_response();
    }
    let decision = match parse_approval_decision(&req) {
        Ok(d) => d,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };
    let eng = state.engine.clone();
    let sid = id.clone();
    let apr_id = approval_id.clone();
    let mut already_resolved = false;
    match tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::ResolveApproval {
            session_id: sid,
            approval_id: apr_id,
            decision,
        })
    })
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(err)) if err.contains("not found or already resolved") => {
            already_resolved = true;
        }
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }

    let eng2 = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng2.session_delegation_status(&id)).await {
        Ok(Ok(mut snap)) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
                obj.insert(
                    "resolved_approval_id".to_owned(),
                    serde_json::json!(approval_id),
                );
                if already_resolved {
                    obj.insert("already_resolved".to_owned(), serde_json::json!(true));
                }
            }
            Json(snap).into_response()
        }
        Ok(Err(err)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ElicitationSessionApiRequest {
    pub(super) elicitation_id: String,
    #[serde(default)]
    pub(super) decision: Option<workbench_proto::ElicitationDecision>,
    #[serde(default)]
    pub(super) action: Option<String>,
    #[serde(default)]
    pub(super) content: Option<serde_json::Map<String, serde_json::Value>>,
}

pub(super) fn parse_elicitation_decision(
    req: &ElicitationSessionApiRequest,
) -> Result<workbench_proto::ElicitationDecision, String> {
    if let Some(ref d) = req.decision {
        return Ok(d.clone());
    }
    let action = req
        .action
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    match action.as_str() {
        "accept" | "submit" | "approve" => Ok(workbench_proto::ElicitationDecision::Accept {
            content: req.content.clone().unwrap_or_default(),
        }),
        "decline" | "deny" | "reject" => Ok(workbench_proto::ElicitationDecision::Decline),
        "cancel" => Ok(workbench_proto::ElicitationDecision::Cancel),
        other => Err(format!(
            "unknown elicitation action `{other}` (expected accept|decline|cancel)"
        )),
    }
}

pub(super) async fn api_session_elicitation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    Json(req): Json<ElicitationSessionApiRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !principal.is_local_owner() {
        let bot_store = workbench_core::bots::BotStore::open_default();
        let sess_source = resolve_session_source(&state.engine, &id, &bot_store);
        if !can_approve_session(&principal, sess_source.as_deref(), &bot_store) {
            return json_err(
                StatusCode::FORBIDDEN,
                format!(
                    "principal `{}` is not authorized to respond to elicitation prompts for session `{id}`",
                    principal.canonical_id()
                ),
            );
        }
    }
    let elicitation_id = req.elicitation_id.trim().to_owned();
    if elicitation_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "`elicitation_id` must not be empty" })),
        )
            .into_response();
    }
    let decision = match parse_elicitation_decision(&req) {
        Ok(d) => d,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
    };
    let eng = state.engine.clone();
    let sid = id.clone();
    let elc_id = elicitation_id.clone();
    let was_pending = match tokio::task::spawn_blocking(move || {
        let pending_before = eng
            .get_session_snapshot_no_focus(&sid, Default::default())
            .ok()
            .is_some_and(|s| {
                s.pending_elicitations
                    .iter()
                    .any(|e| e.elicitation_id == elc_id)
            });
        eng.execute_command(ClientCommand::ResolveElicitation {
            session_id: sid,
            elicitation_id: elc_id,
            decision,
        })
        .map(|_| pending_before)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(err)) if err.contains("not found") => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    Json(serde_json::json!({
        "ok": true,
        "session_id": id,
        "resolved_elicitation_id": elicitation_id,
        "already_resolved": !was_pending,
    }))
    .into_response()
}

pub(super) async fn api_session_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let eng = state.engine.clone();
    let sid = id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::Interrupt {
            session_id: sid,
            worker_id: None,
        })
    })
    .await;
    let eng2 = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng2.session_delegation_status(&id)).await {
        Ok(Ok(mut snap)) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
                obj.insert("cancelled".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Ok(Err(err)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_detach_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let eng = state.engine.clone();
    let sid = id.clone();
    match tokio::task::spawn_blocking(move || eng.detach_session_parent(&sid)).await {
        Ok(Ok(detached)) => {
            if let Ok(mut guard) = state.delivered_wakeup_keys.lock() {
                guard.remove(&id);
            }
            Json(serde_json::json!({
                "ok": true,
                "session_id": id,
                "detached": detached,
            }))
            .into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    match state.engine.delete_session(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

pub(super) async fn api_session_tree(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TreeQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let limit = Some(q.limit.unwrap_or(120));
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_wal_tree(&id, limit)).await {
        Ok(Ok(tree)) => Json(tree).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_session_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
        return resp;
    }
    let engine = state.engine.clone();
    match tokio::task::spawn_blocking(move || engine.get_context_breakdown(&id)).await {
        Ok(Ok(bd)) => Json(bd).into_response(),
        Ok(Err(msg)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}
