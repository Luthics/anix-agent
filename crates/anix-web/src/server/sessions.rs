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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let include_archived = q.include_archived.unwrap_or(false);
    let sess_gen = state.engine.sessions_generation();
    let etag = if include_archived {
        format!("\"sg-{sess_gen}-all\"")
    } else {
        // Include a 15-minute bucket so finished subagents transition cleanly to cold even on idle hosts.
        let bucket = (workbench_core::models::now_unix_secs().max(0) as u64) / 900;
        format!("\"sg-{sess_gen}-hot-{bucket}\"")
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
    match tokio::task::spawn_blocking(move || engine.list_sessions_filtered(include_archived)).await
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
    Json(req): Json<CreateSessionRequest>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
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

pub(super) async fn api_get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SessionGetQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let opts = SnapshotOptions {
        limit_turns: q.limit_turns,
        limit_items: q.limit_items,
        slim: parse_bool_param(q.slim.as_deref()),
    };
    match tokio::task::spawn_blocking(move || engine.open_or_get_session_with_options(&id, opts))
        .await
    {
        Ok(Ok(snap)) => Json(snap).into_response(),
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

    let next_hop = req.hop.saturating_add(1);
    let formatted = if let Some(ref from_sid) = req
        .from_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("[from session: {from_sid} | anix-hop: {next_hop}]\n{text}")
    } else {
        text.to_owned()
    };

    let engine = state.engine.clone();
    let target_sid = id.clone();
    let wait_s = req.wait_s.filter(|&s| s > 0).map(|s| s.clamp(1, 120));
    let mut rx = wait_s.map(|_| state.engine.subscribe_events());
    let initial_turns = if wait_s.is_some() {
        let eng = state.engine.clone();
        let sid_q = target_sid.clone();
        tokio::task::spawn_blocking(move || {
            eng.session_delegation_status(&sid_q)
                .ok()
                .and_then(|v| v.get("turns").and_then(serde_json::Value::as_u64))
                .unwrap_or(0)
        })
        .await
        .unwrap_or(0)
    } else {
        0
    };
    let cmd = ClientCommand::SendPrompt {
        session_id: id,
        worker_id: req.worker_id,
        text: formatted,
        media_ids: req.media_ids,
        local_media: Vec::new(),
        delivery: req.delivery,
    };
    match tokio::task::spawn_blocking(move || engine.execute_command(cmd)).await {
        Ok(Ok(_)) => {
            if let (Some(secs), Some(ref mut event_rx)) = (wait_s, rx.as_mut()) {
                let _waiter = WaiterGuard::enter(&state.active_waiters, &target_sid);
                match wait_for_session_turn_end(
                    &state.engine,
                    &target_sid,
                    event_rx,
                    true,
                    initial_turns,
                    Duration::from_secs(secs),
                )
                .await
                {
                    Ok(mut snap) => {
                        if let Some(obj) = snap.as_object_mut() {
                            obj.insert("ok".to_owned(), serde_json::json!(true));
                            obj.insert("mode".to_owned(), serde_json::json!("prompt"));
                            obj.insert("hop".to_owned(), serde_json::json!(next_hop));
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
            Json(serde_json::json!({
                "ok": true,
                "mode": "prompt",
                "session_id": target_sid,
                "hop": next_hop,
            }))
            .into_response()
        }
        Ok(Err(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": msg })),
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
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
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct WaitSessionApiRequest {
    #[serde(default)]
    timeout_s: Option<u64>,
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
    let top = std::process::Command::new("git")
        .arg("-C")
        .arg(base_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("failed checking git repository: {e}"))?;
    if !top.status.success() {
        return Err(
            "`workspace: worktree` requires a git repository (use `readonly` for non-git directories)"
                .to_owned(),
        );
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| workbench_proto::discover_home_dir().map(|h| h.join(".local").join("share")))
        .unwrap_or_else(std::env::temp_dir);
    let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let wt_dir = data_home
        .join("anix")
        .join("worktrees")
        .join(format!("sub-{short}"));
    if let Some(parent) = wt_dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let branch = format!("anix/sub-{short}");
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["worktree", "add", "-b", &branch])
        .arg(&wt_dir)
        .arg("HEAD")
        .output()
        .map_err(|e| format!("failed spawning `git worktree add`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`git worktree add` failed: {}", stderr.trim()));
    }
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
        "plan" | "readonly" | "ro" => Ok((Some(workbench_proto::ApprovalPolicy::Plan), None)),
        other
            if !is_native
                && other.len() <= 64
                && other
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')) =>
        {
            let aligned = workbench_proto::policy_for_acp_mode(val);
            Ok((Some(aligned), Some(val.to_owned())))
        }
        other => Err(format!(
            "unknown permission policy `{other}` (expected `auto`, `ask`, `plan`, or a backend-native ACP mode ID such as `agent-full-access`)"
        )),
    }
}

pub(super) fn resolve_delegated_policy(
    explicit_policy: Option<workbench_proto::ApprovalPolicy>,
    workspace_mode: &str,
    parent_policy: Option<workbench_proto::ApprovalPolicy>,
    node_default_policy: workbench_proto::ApprovalPolicy,
) -> workbench_proto::ApprovalPolicy {
    if let Some(p) = explicit_policy {
        return p;
    }
    if workspace_mode == "readonly" {
        workbench_proto::ApprovalPolicy::Plan
    } else {
        parent_policy.unwrap_or(node_default_policy)
    }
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
            "- constraint: Isolated git worktree. Leave changes clean and summarize modified files.\n",
        );
    } else if policy == workbench_proto::ApprovalPolicy::Plan {
        out.push_str(
            "- constraint: READ-ONLY mode. Do NOT modify files or run mutating commands.\n",
        );
    } else {
        out.push_str(
            "- constraint: Shared workspace directory. Only make changes explicitly requested by the task.\n",
        );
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
        let turns = snap
            .get("turns")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if is_busy {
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

pub(super) fn is_delegated_list_item(s: &workbench_proto::SessionListItem) -> bool {
    s.parent_session_id
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
        || s.delegated_by
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
}

/// Resolve the parent Workbench session for a delegated subagent:
/// - Never attaches a subagent under another delegated sibling (prevents staircase chains like W1 -> W2 -> W3).
/// - Normalizes any explicit parent ID up to its top-level root ancestor (1-level subagent tree).
/// - When inferred from the shared static `"anix"` MCP server, matches busy non-delegated root sessions by
///   exact `cwd` -> deepest ancestor `cwd` -> descendant `cwd` -> single busy root fallback.
pub(super) fn resolve_delegated_parent_session_id(
    explicit_parent: Option<&str>,
    explicit_cwd: Option<&std::path::Path>,
    sessions: &[workbench_proto::SessionListItem],
) -> Option<String> {
    let by_id: std::collections::HashMap<&str, &workbench_proto::SessionListItem> =
        sessions.iter().map(|s| (s.id.as_str(), s)).collect();

    if let Some(raw_pid) = explicit_parent.map(str::trim).filter(|s| !s.is_empty()) {
        let mut cur = raw_pid;
        let mut visited = std::collections::HashSet::new();
        visited.insert(cur);
        for _ in 0..16 {
            let Some(item) = by_id.get(cur) else {
                break;
            };
            let Some(next_pid) = item
                .parent_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                break;
            };
            if !visited.insert(next_pid) {
                break;
            }
            cur = next_pid;
        }
        return Some(cur.to_owned());
    }

    let busy_roots: Vec<&workbench_proto::SessionListItem> = sessions
        .iter()
        .filter(|s| s.is_busy && !is_delegated_list_item(s))
        .collect();

    if let Some(want_cwd) = explicit_cwd {
        if let Some(m) = busy_roots
            .iter()
            .find(|s| std::path::Path::new(&s.cwd) == want_cwd)
        {
            return Some(m.id.clone());
        }
        if let Some(m) = busy_roots
            .iter()
            .filter_map(|s| {
                let root = std::path::Path::new(&s.cwd);
                want_cwd
                    .starts_with(root)
                    .then_some((root.components().count(), *s))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, s)| s)
        {
            return Some(m.id.clone());
        }
        if let Some(m) = busy_roots
            .iter()
            .find(|s| std::path::Path::new(&s.cwd).starts_with(want_cwd))
        {
            return Some(m.id.clone());
        }
    }

    (busy_roots.len() == 1).then(|| busy_roots[0].id.clone())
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
                "error": "`profile` is required (e.g. `codex`, `agy`, `claude`, `gemini`, or `anix`)"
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
        .unwrap_or("readonly")
        .to_ascii_lowercase()
        .as_str()
    {
        "readonly" | "read-only" | "ro" => "readonly".to_owned(),
        "worktree" | "wt" => "worktree".to_owned(),
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!("unknown workspace mode `{other}` (expected `readonly` or `worktree`)")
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

    let explicit_parent = req
        .parent_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let parent_node = req
        .parent_node
        .as_deref()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("local")
                && local_node_id.as_deref() != Some(*s)
        })
        .map(str::to_owned);
    let explicit_cwd = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir());

    // For local parents, resolve strictly to a non-delegated local root session (never chain
    // sibling subagents). For cross-node parents, preserve the remote `(parent_node, parent_sid)`
    // verbatim so approvals & completions wake the remote parent orchestrator.
    let (parent_sid, parent_info) = if parent_node.is_some() {
        (explicit_parent.clone(), None)
    } else {
        let all_sessions = state.engine.list_sessions();
        let resolved = resolve_delegated_parent_session_id(
            explicit_parent.as_deref(),
            explicit_cwd.as_deref(),
            &all_sessions,
        );
        let info = resolved
            .as_deref()
            .and_then(|pid| state.engine.session_cwd_and_policy(pid));
        (resolved, info)
    };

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

    let node_default_policy = state.engine.default_approval_policy();
    let policy = resolve_delegated_policy(
        explicit_policy,
        &workspace_mode,
        parent_info.map(|(_, p)| p),
        node_default_policy,
    );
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
    let send_res = tokio::task::spawn_blocking(move || {
        eng_send.execute_command(ClientCommand::SendPrompt {
            session_id: sid_send,
            worker_id: None,
            text: prompt_text,
            media_ids: Vec::new(),
            local_media: Vec::new(),
            delivery: workbench_proto::PromptDelivery::Queue,
        })
    })
    .await;
    match send_res {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "id": sid, "error": err })),
            )
                .into_response();
        }
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }

    let wait_s = req.wait_s.unwrap_or(45).clamp(1, 120);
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
    let timeout_s = req.timeout_s.unwrap_or(45).clamp(1, 120);
    let mut rx = state.engine.subscribe_events();
    let _waiter = WaiterGuard::enter(&state.active_waiters, &id);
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
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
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

pub(super) fn format_parent_approval_wakeup(
    child_ref: &str,
    title: &str,
    approval: &workbench_proto::ApprovalSummary,
) -> String {
    format!(
        "[Subagent Approval Required]\n\
         - child_id: {child_ref}\n\
         - title: {title}\n\
         - approval_id: {}\n\
         - cwd: {}\n\
         - command: {}\n\n\
         Review this command against your delegated task scope. Call `anix` MCP `approve(id=\"{child_ref}\", approval_id=\"{}\", action=\"allow_once\"|\"allow_always_session\"|\"deny\", reason=...)` to resolve it, or ask the user in your own reply if human confirmation is needed.",
        approval.approval_id, approval.cwd, approval.cmd, approval.approval_id
    )
}

pub(super) fn format_parent_completion_wakeup(child_ref: &str, snap: &serde_json::Value) -> String {
    let title = snap
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(child_ref);
    let status = snap
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("done");
    let turns = snap
        .get("turns")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let mut msg = format!(
        "[Subagent Turn Completed]\n\
         - child_id: {child_ref}\n\
         - title: {title}\n\
         - status: {status}\n\
         - turns: {turns}\n"
    );
    if let Some(branch) = snap
        .get("branch")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msg.push_str(&format!("- branch: {branch}\n"));
    }
    if let Some(diffstat) = snap
        .get("diffstat")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msg.push_str(&format!("- diffstat:\n{diffstat}\n"));
    }
    if let Some(summary) = snap
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        msg.push_str(&format!("\nLatest reply:\n{summary}\n"));
    }
    msg.push_str(&format!(
        "\n(If the subagent asked a clarifying question or needs follow-up, answer it via `anix` MCP `send(id=\"{child_ref}\", message=\"...\")`.)"
    ));
    msg
}

pub(super) async fn deliver_parent_wakeup(
    state: AppState,
    parent_node: Option<String>,
    parent_session_id: String,
    child_ref: String,
    text: String,
) {
    let local_node_id = state.hive.as_ref().map(|h| h.mesh_shared.node_id.clone());
    let remote_target = parent_node.as_deref().map(str::trim).filter(|n| {
        !n.is_empty() && !n.eq_ignore_ascii_case("local") && local_node_id.as_deref() != Some(*n)
    });

    if let Some(remote_node) = remote_target {
        let Some(ref hive) = state.hive else {
            return;
        };
        let payload = serde_json::json!({
            "text": text,
            "from_session": child_ref,
            "hop": 1,
            "delivery": "queue",
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let api_path = format!("api/sessions/{parent_session_id}/send");
            let _ = call_internal_json_on_remote_node(hive, remote_node, "POST", &api_path, &bytes)
                .await;
        }
        return;
    }

    let eng = state.engine.clone();
    let _ = tokio::task::spawn_blocking(move || {
        eng.execute_command(ClientCommand::SendPrompt {
            session_id: parent_session_id,
            worker_id: None,
            text,
            media_ids: Vec::new(),
            local_media: Vec::new(),
            delivery: workbench_proto::PromptDelivery::Queue,
        })
    })
    .await;
}

/// Daemon background watcher implementing reactive parent ownership ("whoever spawns a subagent
/// owns it"): automatically wakes up the parent session (local or remote Hive node) whenever a
/// delegated child requests approval or finishes a turn, unless the parent is already synchronously
/// blocking inside `/wait` / `/delegate` / `/send?wait_s`.
pub async fn run_delegated_parent_wakeup_loop(state: AppState, stop: Arc<AtomicBool>) {
    let mut rx = state.engine.subscribe_events();
    let mut was_busy: HashMap<String, bool> = state
        .engine
        .list_sessions()
        .into_iter()
        .map(|s| (s.id, s.is_busy))
        .collect();
    let mut notified_approvals: HashSet<String> = HashSet::new();
    let mut last_notified_turn: HashMap<String, (u64, String)> = HashMap::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let ev = match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Ok((_, ev))) => ev,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => continue,
        };

        match ev {
            ServerEvent::Snapshot { snapshot } => {
                let busy = snapshot.workers.iter().any(|w| w.busy);
                was_busy.insert(snapshot.session_id.clone(), busy);
            }
            ServerEvent::ApprovalResolved { approval_id, .. } => {
                notified_approvals.remove(&approval_id);
            }
            ServerEvent::ApprovalRequested {
                session_id,
                approval,
                ..
            } => {
                if notified_approvals.len() > 2048 {
                    notified_approvals.clear();
                }
                if !notified_approvals.insert(approval.approval_id.clone()) {
                    continue;
                }
                let eng = state.engine.clone();
                let sid = session_id.clone();
                let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid)).await
                else {
                    continue;
                };
                if has_active_waiter(&state.active_waiters, &session_id) {
                    continue;
                }
                let Some(parent_sid) = snap
                    .get("parent_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let parent_node = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let title = snap
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&session_id);
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let child_ref = match (&parent_node, local_node) {
                    (Some(_), Some(ln)) => format!("{ln}:{session_id}"),
                    _ => session_id.clone(),
                };
                let msg = format_parent_approval_wakeup(&child_ref, title, &approval);
                let st_send = state.clone();
                tokio::spawn(async move {
                    deliver_parent_wakeup(st_send, parent_node, parent_sid, child_ref, msg).await;
                });
            }
            ServerEvent::WorkersUpdated {
                session_id,
                workers,
                ..
            } => {
                let now_busy = workers.iter().any(|w| w.busy);
                let prev_busy = was_busy
                    .insert(session_id.clone(), now_busy)
                    .unwrap_or(false);
                if !(prev_busy && !now_busy) {
                    continue;
                }
                let eng = state.engine.clone();
                let sid = session_id.clone();
                let Ok(Ok(snap)) =
                    tokio::task::spawn_blocking(move || eng.session_delegation_status(&sid)).await
                else {
                    continue;
                };
                if has_active_waiter(&state.active_waiters, &session_id) {
                    continue;
                }
                if snap
                    .get("has_pending_approval")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let Some(parent_sid) = snap
                    .get("parent_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let turns = snap
                    .get("turns")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                let summary_str = snap
                    .get("summary")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                if turns == 0 && summary_str.is_empty() {
                    // Ignore initial ACP process boot idle transition before any turn ran.
                    continue;
                }
                let dedup_key = (turns, summary_str);
                if last_notified_turn.get(&session_id) == Some(&dedup_key) {
                    continue;
                }
                if last_notified_turn.len() > 2048 {
                    last_notified_turn.clear();
                }
                last_notified_turn.insert(session_id.clone(), dedup_key);
                let parent_node = snap
                    .get("parent_node")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let local_node = state.hive.as_ref().map(|h| h.mesh_shared.node_id.as_str());
                let child_ref = match (&parent_node, local_node) {
                    (Some(_), Some(ln)) => format!("{ln}:{session_id}"),
                    _ => session_id.clone(),
                };
                let msg = format_parent_completion_wakeup(&child_ref, &snap);
                let st_send = state.clone();
                tokio::spawn(async move {
                    deliver_parent_wakeup(st_send, parent_node, parent_sid, child_ref, msg).await;
                });
            }
            _ => {}
        }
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
