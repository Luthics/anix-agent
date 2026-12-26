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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
        // Include a 15-minute bucket so finished subagents transition cleanly to cold even on idle hosts.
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
    let opts = SnapshotOptions {
        limit_turns: q.limit_turns,
        limit_items: q.limit_items,
        slim: parse_bool_param(q.slim.as_deref()),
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let opts = SnapshotOptions {
        limit_turns: q.limit_turns.or(Some(15)),
        limit_items: q.limit_items.or(Some(120)),
        slim: q.slim.as_deref().is_none_or(|v| parse_bool_param(Some(v))),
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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

    let submission = workbench_host::PromptSubmission {
        session_id: id,
        worker_id: req.worker_id,
        text: clean_text,
        media_ids: req.media_ids,
        local_media: Vec::new(),
        delivery: requested_delivery,
        message_id: caller_message_id.clone(),
        visual_ui: req.visual_ui,
    };
    let origin_for_submit = prompt_origin.clone();
    match tokio::task::spawn_blocking(move || {
        engine.submit_prompt_tracked(submission, origin_for_submit)
    })
    .await
    {
        Ok(Ok(submit_out)) => {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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

#[derive(Debug, Deserialize)]
pub(super) struct DelegateSessionApiRequest {
    profile: String,
    task: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    parent_node: Option<String>,
    /// Explicitly create an isolated root session without inheriting or inferring any parent session.
    #[serde(default)]
    no_parent: bool,
    #[serde(default)]
    delegated_by: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    context_files: Vec<String>,
    #[serde(default)]
    wait_s: Option<u64>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    workflow_run_id: Option<String>,
    #[serde(default)]
    workflow_step_key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct WaitSessionApiRequest {
    #[serde(default)]
    timeout_s: Option<u64>,
    #[serde(default)]
    from_session: Option<String>,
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

pub(super) struct WaiterGuard {
    map: Arc<StdMutex<HashMap<String, usize>>>,
    session_id: String,
}

impl WaiterGuard {
    pub(super) fn enter(map: &Arc<StdMutex<HashMap<String, usize>>>, session_id: &str) -> Self {
        if let Ok(mut g) = map.lock() {
            *g.entry(session_id.to_owned()).or_insert(0) += 1;
        }
        Self {
            map: Arc::clone(map),
            session_id: session_id.to_owned(),
        }
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.map.lock()
            && let Some(cnt) = g.get_mut(&self.session_id)
        {
            if *cnt <= 1 {
                g.remove(&self.session_id);
            } else {
                *cnt -= 1;
            }
        }
    }
}

pub(super) fn has_active_waiter(
    map: &Arc<StdMutex<HashMap<String, usize>>>,
    session_id: &str,
) -> bool {
    map.lock()
        .ok()
        .and_then(|g| g.get(session_id).copied())
        .unwrap_or(0)
        > 0
}

pub(super) fn create_managed_worktree(
    base_cwd: &std::path::Path,
) -> Result<(PathBuf, String, PathBuf), String> {
    let data_home = workbench_proto::xdg_data_root().unwrap_or_else(std::env::temp_dir);
    let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let wt_dir = data_home
        .join("anix")
        .join("worktrees")
        .join(format!("sub-{short}"));
    let branch = format!("anix/sub-{short}");
    let repo_root =
        workbench_core::worktree::create_named_git_worktree(base_cwd, &wt_dir, &branch)?;
    Ok((wt_dir, branch, repo_root))
}

pub(super) fn parse_delegated_policy(
    raw: Option<&str>,
    is_native: bool,
) -> Result<(Option<workbench_proto::ApprovalPolicy>, Option<String>), String> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((None, None));
    };
    match val.to_ascii_lowercase().as_str() {
        "auto" => Ok((Some(workbench_proto::ApprovalPolicy::Auto), None)),
        "ask" => Ok((Some(workbench_proto::ApprovalPolicy::Ask), None)),
        "plan" => Ok((Some(workbench_proto::ApprovalPolicy::Plan), None)),
        other
            if !is_native
                && !matches!(other, "readonly" | "ro")
                && other.len() <= 64
                && other
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')) =>
        {
            let aligned = workbench_proto::policy_for_acp_mode(val);
            Ok((Some(aligned), Some(val.to_owned())))
        }
        other => Err(format!(
            "unknown permission policy `{other}` (expected `plan`, `ask`, `auto`, or a backend-native ACP mode ID such as `agent-full-access`)"
        )),
    }
}

pub(super) fn resolve_delegated_policy(
    explicit_policy: Option<workbench_proto::ApprovalPolicy>,
) -> workbench_proto::ApprovalPolicy {
    explicit_policy.unwrap_or(workbench_proto::ApprovalPolicy::Plan)
}

/// Guard against remote writable delegation mutating an unspecified default directory on another
/// machine: cross-node `policy: ask|auto` MUST supply an explicit target `cwd`.
pub(super) fn validate_remote_write_cwd(
    is_remote: bool,
    policy: workbench_proto::ApprovalPolicy,
    explicit_cwd: Option<&std::path::Path>,
) -> Result<(), String> {
    if is_remote && policy != workbench_proto::ApprovalPolicy::Plan && explicit_cwd.is_none() {
        return Err(
            "remote writable delegation (`policy: ask|auto` on another node) requires an explicit `cwd` on the target machine; pass `cwd` explicitly or omit `policy` (`plan`) for read-only inspection"
                .to_owned(),
        );
    }
    Ok(())
}

pub(super) fn build_delegated_prompt(
    task: &str,
    workspace_mode: &str,
    policy: workbench_proto::ApprovalPolicy,
    cwd: &std::path::Path,
    parent_session_id: Option<&str>,
    parent_node: Option<&str>,
    context_files: &[String],
) -> String {
    let mut out = String::new();
    out.push_str("[Anix Delegated Subagent]\n");
    if let Some(pid) = parent_session_id {
        if let Some(pnode) = parent_node {
            out.push_str(&format!("- parent_session: {pnode}:{pid}\n"));
        } else {
            out.push_str(&format!("- parent_session: {pid}\n"));
        }
    }
    out.push_str(&format!("- workspace_mode: {workspace_mode}\n"));
    out.push_str(&format!("- permission_policy: {}\n", policy.as_str()));
    out.push_str(&format!("- cwd: {}\n", cwd.display()));
    out.push_str(
        "- owner_protocol: You were spawned by an orchestrator agent, not a human user. If you hit ambiguity or need clarification, DO NOT wait for human UI input — end your turn and ask your orchestrator clearly in your reply so it can answer via follow-up.\n",
    );
    if workspace_mode == "worktree" {
        out.push_str(
            "- workspace_constraint: Isolated git worktree. Leave changes clean and summarize modified files.\n",
        );
    } else {
        out.push_str("- workspace_constraint: Running directly in target directory.\n");
    }
    match policy {
        workbench_proto::ApprovalPolicy::Plan => {
            out.push_str(
                "- permission_constraint: READ-ONLY (`plan`) policy. Do NOT modify files or run mutating commands.\n",
            );
        }
        workbench_proto::ApprovalPolicy::Ask => {
            out.push_str(
                "- permission_constraint: `ask` policy. Only make changes explicitly requested by the task; mutating commands require approval.\n",
            );
        }
        workbench_proto::ApprovalPolicy::Auto => {
            out.push_str(
                "- permission_constraint: `auto` policy. Only make changes explicitly requested by the task.\n",
            );
        }
    }
    if !context_files.is_empty() {
        out.push_str("- context_files:\n");
        for f in context_files {
            out.push_str(&format!("  - {f}\n"));
        }
    }
    out.push_str("\nTask:\n");
    out.push_str(task.trim());
    out
}

pub(super) async fn wait_for_session_turn_end(
    engine: &WorkbenchEngine,
    session_id: &str,
    rx: &mut tokio::sync::broadcast::Receiver<(u64, workbench_proto::ServerEvent)>,
    require_busy_or_turn_advance: bool,
    initial_turns: u64,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + timeout;
    let mut saw_busy = false;
    loop {
        let eng = engine.clone();
        let sid = session_id.to_owned();
        let snap = tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid))
            .await
            .map_err(|e| e.to_string())??;
        let has_pending_approval = snap
            .get("has_pending_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if has_pending_approval {
            // Immediately return pending approvals to the waiting parent agent so the
            // orchestrator can inspect & resolve them via `anix.approve` without deadlocking.
            return Ok(snap);
        }
        let is_busy = snap
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| s == "running");
        let queued_count = snap
            .get("queued_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let turns = snap
            .get("turns")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if is_busy || queued_count > 0 {
            saw_busy = true;
        } else if !require_busy_or_turn_advance || saw_busy || turns > initial_turns {
            return Ok(snap);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(snap);
        }
        let step = (deadline - now).min(Duration::from_millis(400));
        let _ = tokio::time::timeout(step, rx.recv()).await;
    }
}

pub(super) fn resolve_delegated_parent_session_id(
    explicit_parent: Option<&str>,
    explicit_cwd: Option<&std::path::Path>,
    sessions: &[workbench_proto::SessionListItem],
) -> Option<String> {
    workbench_proto::resolve_delegated_parent_session_id(explicit_parent, explicit_cwd, sessions)
}

/// Resolve `(parent_node, parent_session_id)` for `POST /api/sessions/delegate`:
/// - For cross-node callers (explicit `parent_node` OR authenticated remote Hive peer via
///   `x-anix-verified-caller`), NEVER infer a local parent session on the target node — an older
///   peer omitting `parent_node`/`parent_session_id` must never hijack an unrelated local chat!
/// - When an authenticated remote peer supplies `parent_session_id` without `parent_node`, bind
///   `parent_node` to the verified remote caller so completion wakeups route back accurately.
pub(super) fn resolve_delegate_parent_binding(
    is_remote_mesh_caller: bool,
    verified_caller: &str,
    req_parent_node: Option<&str>,
    explicit_parent: Option<&str>,
    explicit_cwd: Option<&std::path::Path>,
    local_node_id: Option<&str>,
    local_sessions: &[workbench_proto::SessionListItem],
) -> (Option<String>, Option<String>) {
    let explicit_parent = explicit_parent
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut parent_node = req_parent_node
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local") && local_node_id != Some(*s))
        .map(str::to_owned);
    if is_remote_mesh_caller && parent_node.is_none() && explicit_parent.is_some() {
        parent_node = Some(verified_caller.to_owned());
    }
    if parent_node.is_some() || is_remote_mesh_caller {
        (parent_node, explicit_parent)
    } else {
        let resolved = resolve_delegated_parent_session_id(
            explicit_parent.as_deref(),
            explicit_cwd,
            local_sessions,
        );
        (None, resolved)
    }
}

pub(super) async fn api_delegate_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<DelegateSessionApiRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let profile = req.profile.trim().to_owned();
    let task = req.task.trim().to_owned();
    if profile.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "`profile` is required (e.g. `codex`, `agy`, `claude`, `dsh`, or `anix`)"
            })),
        )
            .into_response();
    }
    if task.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "`task` must not be empty" })),
        )
            .into_response();
    }
    let workspace_mode = match req
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("direct")
        .to_ascii_lowercase()
        .as_str()
    {
        "direct" => "direct".to_owned(),
        "worktree" => "worktree".to_owned(),
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("unknown workspace mode `{other}` (expected `direct` or `worktree`)")
                })),
            )
                .into_response();
        }
    };

    let is_native = profile.eq_ignore_ascii_case("anix");
    let (explicit_policy, explicit_acp_mode) =
        match parse_delegated_policy(req.policy.as_deref(), is_native) {
            Ok(p) => p,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": err })),
                )
                    .into_response();
            }
        };

    let (verified_caller, is_remote_mesh_caller) = verified_audit_caller(&state, &headers);
    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let explicit_cwd = match req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let p = PathBuf::from(raw);
            if !p.is_dir() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": format!("target cwd `{raw}` does not exist or is not a directory")
                    })),
                )
                    .into_response();
            }
            Some(p)
        }
        None => None,
    };

    let explicit_parent = req
        .parent_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let suppress_parent = req.no_parent
        || (req
            .workflow_run_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && explicit_parent.is_none());
    let local_sessions = if suppress_parent || is_remote_mesh_caller || req.parent_node.is_some() {
        Vec::new()
    } else {
        state.engine.list_sessions()
    };
    let (parent_node, parent_sid) = if suppress_parent {
        (None, None)
    } else {
        resolve_delegate_parent_binding(
            is_remote_mesh_caller,
            &verified_caller,
            req.parent_node.as_deref(),
            explicit_parent,
            explicit_cwd.as_deref(),
            local_node_id.as_deref(),
            &local_sessions,
        )
    };
    let parent_info = if parent_node.is_some() || is_remote_mesh_caller {
        None
    } else {
        parent_sid
            .as_deref()
            .and_then(|pid| state.engine.session_cwd_and_policy(pid))
    };

    let (policy, explicit_acp_mode) = clamp_workflow_policy(
        req.workflow_run_id.as_deref(),
        resolve_delegated_policy(explicit_policy),
        explicit_acp_mode,
    );
    if let Err(err) =
        validate_remote_write_cwd(is_remote_mesh_caller, policy, explicit_cwd.as_deref())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response();
    }

    let base_cwd = explicit_cwd
        .or_else(|| parent_info.as_ref().map(|(c, _)| c.clone()))
        .unwrap_or_else(|| PathBuf::from(state.engine.host_info().cwd));

    let (exec_cwd, wt_branch, wt_repo_root) = if workspace_mode == "worktree" {
        match tokio::task::spawn_blocking(move || create_managed_worktree(&base_cwd)).await {
            Ok(Ok((wt, br, root))) => (wt, Some(br), Some(root)),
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
    } else {
        (base_cwd, None, None)
    };

    let short_title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let line = task.lines().next().unwrap_or(&task).trim();
            let preview: String = line.chars().take(48).collect();
            if is_native {
                format!("[sub] {preview}")
            } else {
                format!("[acp:{profile}] {preview}")
            }
        });

    let create_req = CreateSessionRequest {
        model: req.model.clone(),
        provider: None,
        effort: req.effort.clone(),
        acp_profile: (!is_native).then(|| profile.clone()),
        acp_resume_session: None,
        cwd: Some(exec_cwd.display().to_string()),
        policy: Some(policy),
        acp_mode: explicit_acp_mode,
        title: Some(short_title),
        parent_session_id: parent_sid.clone(),
        parent_node: parent_node.clone(),
        delegated_by: Some(
            req.delegated_by
                .clone()
                .unwrap_or_else(|| "mcp:anix".to_owned()),
        ),
        workspace_mode: Some(workspace_mode.clone()),
        worktree_branch: wt_branch,
        worktree_repo_root: wt_repo_root.map(|p| p.display().to_string()),
        workflow_run_id: req
            .workflow_run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        workflow_step_key: req
            .workflow_step_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        source: None,
        muted_in_sidebar: false,
        background: true,
    };

    let mut rx = state.engine.subscribe_events();
    let eng_create = state.engine.clone();
    let created = match tokio::task::spawn_blocking(move || eng_create.create_session(create_req))
        .await
    {
        Ok(Ok(snap)) => snap,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    };

    let sid = created.session_id.clone();
    link_workflow_session(req.workflow_run_id.as_deref(), &sid);
    let prompt_text = build_delegated_prompt(
        &task,
        &workspace_mode,
        policy,
        &exec_cwd,
        parent_sid.as_deref(),
        parent_node.as_deref(),
        &req.context_files,
    );
    let eng_send = state.engine.clone();
    let sid_send = sid.clone();
    let delegate_origin = if let Some(run_id) = req
        .workflow_run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        workbench_proto::PromptOrigin::Workflow {
            run_id: run_id.to_owned(),
            step: req
                .workflow_step_key
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .to_owned(),
        }
    } else {
        workbench_proto::PromptOrigin::Agent {
            node_id: parent_node.clone(),
            session_id: parent_sid.clone(),
            hop: 1,
            intent: Some(workbench_proto::AgentMessageIntent::DelegatedTask),
            message_id: None,
            in_reply_to: None,
        }
    };
    let delegate_mid = req
        .message_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let send_res = tokio::task::spawn_blocking(move || {
        eng_send.submit_prompt(
            workbench_host::PromptSubmission {
                session_id: sid_send,
                worker_id: Some("main".to_owned()),
                text: prompt_text,
                media_ids: Vec::new(),
                local_media: Vec::new(),
                delivery: workbench_proto::PromptDelivery::Queue,
                message_id: delegate_mid,
                visual_ui: None,
            },
            delegate_origin,
        )
    })
    .await;
    match send_res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "id": sid, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }

    if req.wait_s == Some(0) {
        let eng_status = state.engine.clone();
        let sid_status = sid.clone();
        return match tokio::task::spawn_blocking(move || {
            eng_status.session_delegation_status(&sid_status)
        })
        .await
        {
            Ok(Ok(mut snap)) => {
                if let Some(obj) = snap.as_object_mut() {
                    obj.insert("ok".to_owned(), serde_json::json!(true));
                }
                Json(snap).into_response()
            }
            Ok(Err(err)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "id": sid, "error": err })),
            )
                .into_response(),
            Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        };
    }

    let wait_s = req.wait_s.unwrap_or(45).clamp(1, 1800);
    let _waiter = WaiterGuard::enter(&state.active_waiters, &sid);
    match wait_for_session_turn_end(
        &state.engine,
        &sid,
        &mut rx,
        true,
        0,
        Duration::from_secs(wait_s),
    )
    .await
    {
        Ok(mut snap) => {
            record_delivered_completion_wakeup(&state.delivered_wakeup_keys, &sid, &snap);
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "id": sid, "error": err })),
        )
            .into_response(),
    }
}

pub(super) async fn api_session_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let eng = state.engine.clone();
    match tokio::task::spawn_blocking(move || eng.session_delegation_status(&id)).await {
        Ok(Ok(mut snap)) => {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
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

pub(super) async fn api_session_wait(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let req: WaitSessionApiRequest = if body.is_empty() {
        WaitSessionApiRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let timeout_s = req.timeout_s.unwrap_or(45).clamp(1, 1800);
    let pre = {
        let eng = state.engine.clone();
        let sid_q = id.clone();
        tokio::task::spawn_blocking(move || eng.session_delivery_state(&sid_q, None))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let caller_is_parent = is_true_parent_owner(
        &state,
        &headers,
        req.from_session.as_deref(),
        pre.parent_node.as_deref(),
        pre.parent_session_id.as_deref(),
    );
    let mut rx = state.engine.subscribe_events();
    let _waiter = caller_is_parent.then(|| WaiterGuard::enter(&state.active_waiters, &id));
    match wait_for_session_turn_end(
        &state.engine,
        &id,
        &mut rx,
        false,
        0,
        Duration::from_secs(timeout_s),
    )
    .await
    {
        Ok(mut snap) => {
            if caller_is_parent {
                record_delivered_completion_wakeup(&state.delivered_wakeup_keys, &id, &snap);
            }
            if snap.get("status").and_then(serde_json::Value::as_str) == Some("running")
                && let Some(obj) = snap.as_object_mut()
            {
                obj.remove("summary");
                obj.remove("final_text");
                obj.remove("summary_id");
            }
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("ok".to_owned(), serde_json::json!(true));
            }
            Json(snap).into_response()
        }
        Err(err) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
    }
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
        let sess_source = bot_store
            .list()
            .into_iter()
            .find(|b| b.session_id.as_deref() == Some(id.as_str()))
            .map(|b| format!("bot:{}", b.id))
            .or_else(|| {
                state
                    .engine
                    .list_sessions_filtered(true)
                    .into_iter()
                    .find(|s| s.id == id)
                    .and_then(|s| s.source)
            });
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

pub(super) async fn api_session_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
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
