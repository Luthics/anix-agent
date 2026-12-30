//! Subagent delegation, synchronous turn waiting, and session delegation status endpoints.

use super::*;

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
    parent_bot_id: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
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
    goal_id: Option<&str>,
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
    if let Some(gid) = goal_id.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("- goal_id: {gid}\n"));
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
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
    if let Some(pid) = explicit_parent
        && req.parent_node.is_none()
        && !is_remote_mesh_caller
        && let Err(resp) = ensure_session_view(&state.engine, &principal, pid)
    {
        return resp;
    }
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

    let parent_bot_id = req
        .parent_bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            if parent_node.is_some() || is_remote_mesh_caller {
                return None;
            }
            let pid = parent_sid.as_deref()?;
            let (_, meta) = state.engine.session_meta_on_disk_or_open(pid)?;
            meta.source
                .as_deref()
                .and_then(|src| src.trim().strip_prefix("bot:"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    let clean_goal_id = req
        .goal_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let owner_source = (!principal.is_admin())
        .then(|| format!("principal:{}", principal.canonical_id()));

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
        parent_bot_id,
        goal_id: clean_goal_id.clone(),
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
        source: owner_source,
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
        clean_goal_id.as_deref(),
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_session_view(&state.engine, &principal, &id) {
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
