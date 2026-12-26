use super::*;

pub(super) async fn api_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiffQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let sid = q.session_id;
    match tokio::task::spawn_blocking(move || engine.get_diff(sid.as_deref())).await {
        Ok(diff) => Json(diff).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

pub(super) async fn api_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilesQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    let engine = state.engine.clone();
    let sid = q.session_id;
    let query = q.q;
    match tokio::task::spawn_blocking(move || {
        engine.list_workspace_files(sid.as_deref(), query.as_deref())
    })
    .await
    {
        Ok(files) => Json(files).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ReadFileQuery {
    pub(super) path: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) raw: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_lenient")]
    pub(super) download: Option<bool>,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct DirEntryDto {
    name: String,
    path: String,
    is_dir: bool,
    size: u64,
}

pub(super) fn infer_code_lang(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => "rust",
        Some("ts" | "mts" | "cts") => "typescript",
        Some("tsx") => "tsx",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("jsx") => "jsx",
        Some("py") => "python",
        Some("sh" | "bash" | "zsh") => "bash",
        Some("json" | "jsonl") => "json",
        Some("toml" | "ini" | "cfg" | "conf") => "ini",
        Some("yml" | "yaml") => "yaml",
        Some("md" | "markdown") => "markdown",
        Some("html" | "htm" | "xml" | "vue" | "svg") => "xml",
        Some("css" | "scss") => "css",
        Some("sql") => "sql",
        Some("go") => "go",
        Some("java") => "java",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "cxx" | "hpp") => "cpp",
        Some("diff" | "patch") => "diff",
        _ => "text",
    }
}

pub(super) fn is_safe_inline_image_ext(path: &std::path::Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("avif") => Some("image/avif"),
        Some("bmp") => Some("image/bmp"),
        Some("ico") => Some("image/x-icon"),
        _ => None,
    }
}

pub(super) fn resolve_preview_path(
    raw: &str,
    base_cwd: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("invalid file path".to_owned());
    }
    let owned_decoded;
    let stripped = if trimmed.starts_with("file://") {
        owned_decoded = workbench_proto::decode_file_uri(trimmed)
            .ok_or_else(|| "invalid file:// URI".to_owned())?;
        owned_decoded.as_str()
    } else {
        trimmed
    };
    let expanded = if let Some(rest) = stripped.strip_prefix("~/")
        && let Some(home) = workbench_core::platform::discover_home_dir()
    {
        home.join(rest)
    } else {
        let p = std::path::PathBuf::from(stripped);
        if p.is_absolute() { p } else { base_cwd.join(p) }
    };
    Ok(expanded)
}

pub(super) async fn api_read_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ReadFileQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    const MAX_TEXT_PREVIEW_BYTES: u64 = 512 * 1024;
    const MAX_RAW_DOWNLOAD_BYTES: u64 = 25 * 1024 * 1024;
    const MAX_DIR_ENTRIES: usize = 500;

    let engine = state.engine.clone();
    let sid = q.session_id.clone();
    let raw_path = q.path.clone();
    let want_raw = q.raw.unwrap_or(false);
    let want_download = q.download.unwrap_or(false);

    let res = tokio::task::spawn_blocking(move || -> Result<Response, (StatusCode, String)> {
        let base_cwd = sid
            .as_deref()
            .and_then(|id| engine.open_or_get_session_limited(id, Some(1)).ok())
            .map(|s| s.cwd)
            .unwrap_or_else(|| engine.host_info().cwd.into());
        let resolved =
            resolve_preview_path(&raw_path, &base_cwd).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let meta = std::fs::metadata(&resolved).map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                StatusCode::NOT_FOUND
            } else if e.kind() == std::io::ErrorKind::PermissionDenied {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            (code, format!("cannot access `{}`: {e}", resolved.display()))
        })?;

        let display_path = resolved.display().to_string();
        let name = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&display_path)
            .to_owned();

        if meta.is_dir() {
            if want_raw || want_download {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "cannot download a directory".into(),
                ));
            }
            let rd = std::fs::read_dir(&resolved).map_err(|e| {
                (
                    StatusCode::FORBIDDEN,
                    format!("cannot read directory `{display_path}`: {e}"),
                )
            })?;
            let mut entries = Vec::new();
            let mut truncated = false;
            for item in rd.flatten() {
                if entries.len() >= MAX_DIR_ENTRIES {
                    truncated = true;
                    break;
                }
                let p = item.path();
                let em = item.metadata().ok();
                let is_dir = em.as_ref().is_some_and(|m| m.is_dir());
                let size = em.as_ref().map(|m| m.len()).unwrap_or(0);
                entries.push(DirEntryDto {
                    name: item.file_name().to_string_lossy().into_owned(),
                    path: p.display().to_string(),
                    is_dir,
                    size,
                });
            }
            entries.sort_by(|a, b| {
                b.is_dir.cmp(&a.is_dir).then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
            });
            let parent = resolved.parent().map(|p| p.display().to_string());
            return Ok(Json(serde_json::json!({
                "ok": true,
                "kind": "dir",
                "path": display_path,
                "name": name,
                "parent": parent,
                "entries": entries,
                "truncated": truncated,
            }))
            .into_response());
        }

        let size = meta.len();
        if want_raw || want_download {
            if size > MAX_RAW_DOWNLOAD_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("file exceeds 25 MiB transfer limit ({size} bytes)"),
                ));
            }
            let bytes = std::fs::read(&resolved).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed reading `{display_path}`: {e}"),
                )
            })?;
            let safe_name = name.replace(['"', '\r', '\n', '\\'], "_");
            if want_raw && !want_download {
                if let Some(img_mime) = is_safe_inline_image_ext(&resolved) {
                    return Ok((
                        [
                            (header::CONTENT_TYPE, img_mime.to_owned()),
                            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                            (header::CACHE_CONTROL, "private, max-age=60".to_owned()),
                        ],
                        bytes,
                    )
                        .into_response());
                }
            }
            let mime = mime_guess::from_path(&resolved)
                .first_or_octet_stream()
                .essence_str()
                .to_owned();
            return Ok((
                [
                    (header::CONTENT_TYPE, mime),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{safe_name}\""),
                    ),
                ],
                bytes,
            )
                .into_response());
        }

        if let Some(img_mime) = is_safe_inline_image_ext(&resolved) {
            return Ok(Json(serde_json::json!({
                "ok": true,
                "kind": "image",
                "path": display_path,
                "name": name,
                "size": size,
                "mime": img_mime,
            }))
            .into_response());
        }

        use std::io::Read;
        let mut f = std::fs::File::open(&resolved).map_err(|e| {
            (
                StatusCode::FORBIDDEN,
                format!("cannot open `{display_path}`: {e}"),
            )
        })?;
        let to_read = size.min(MAX_TEXT_PREVIEW_BYTES) as usize;
        let mut buf = vec![0u8; to_read];
        let mut total_read = 0usize;
        while total_read < to_read {
            let n = f.read(&mut buf[total_read..]).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("read failed: {e}"),
                )
            })?;
            if n == 0 {
                break;
            }
            total_read += n;
        }
        buf.truncate(total_read);

        let probe_len = buf.len().min(8192);
        let is_binary = buf[..probe_len].contains(&0);
        if is_binary {
            let mime = mime_guess::from_path(&resolved)
                .first_or_octet_stream()
                .essence_str()
                .to_owned();
            return Ok(Json(serde_json::json!({
                "ok": true,
                "kind": "binary",
                "path": display_path,
                "name": name,
                "size": size,
                "mime": mime,
            }))
            .into_response());
        }

        let content = String::from_utf8_lossy(&buf).into_owned();
        let total_lines = content.lines().count();
        let truncated = size > MAX_TEXT_PREVIEW_BYTES;
        let lang = infer_code_lang(&resolved);
        Ok(Json(serde_json::json!({
            "ok": true,
            "kind": "text",
            "path": display_path,
            "name": name,
            "size": size,
            "content": content,
            "total_lines": total_lines,
            "truncated": truncated,
            "lang": lang,
        }))
        .into_response())
    })
    .await;

    match res {
        Ok(Ok(resp)) => resp,
        Ok(Err((code, msg))) => {
            (code, Json(serde_json::json!({ "ok": false, "error": msg }))).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub(super) async fn api_upload_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    while let Ok(Some(field)) = multipart.next_field().await {
        let filename = field.file_name().unwrap_or("attachment.png").to_owned();
        let mime = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_owned();
        match field.bytes().await {
            Ok(data) if !data.is_empty() => {
                return match state.engine.store_media(filename, mime, data.to_vec()) {
                    Ok(dto) => (StatusCode::CREATED, Json(dto)).into_response(),
                    Err(msg) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": msg })),
                    )
                        .into_response(),
                };
            }
            Ok(_) => {}
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": "missing file upload field" })),
    )
        .into_response()
}

pub(super) async fn api_get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, q.token.as_deref()) {
        return resp;
    }
    match state.engine.load_media(&id) {
        Some((mime, bytes)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        None => (StatusCode::NOT_FOUND, "media not found").into_response(),
    }
}

pub(super) struct WsInitParams {
    session_id: Option<String>,
    since_seq: Option<u64>,
    opts: SnapshotOptions,
    compress: bool,
    events_only: bool,
    prompt_origin: workbench_proto::PromptOrigin,
    principal: hive_auth::Principal,
}

pub(super) async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q_tok = params.get("token").map(String::as_str);
    let principal = match resolve_principal(&state, &headers, q_tok) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (verified_caller, is_remote) = verified_audit_caller(&state, &headers);
    let prompt_origin = if is_trusted_human_ingress(&state, &headers) {
        workbench_proto::PromptOrigin::Human
    } else {
        workbench_proto::PromptOrigin::Agent {
            node_id: is_remote.then_some(verified_caller),
            session_id: None,
            hop: 1,
            intent: None,
            message_id: None,
            in_reply_to: None,
        }
    };
    let limit_turns = params
        .get("limit_turns")
        .and_then(|s| s.parse::<usize>().ok())
        .or(Some(30));
    let limit_items = params
        .get("limit_items")
        .and_then(|s| s.parse::<usize>().ok());
    let since_seq = params.get("since_seq").and_then(|s| s.parse::<u64>().ok());
    let slim = parse_bool_param(params.get("slim").map(String::as_str));
    let compress = parse_bool_param(params.get("gz").map(String::as_str));
    let events_only = params
        .get("mode")
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("events"));
    let init = WsInitParams {
        session_id: params.get("session_id").cloned(),
        since_seq,
        opts: SnapshotOptions {
            limit_turns,
            limit_items,
            slim,
        },
        compress,
        events_only,
        prompt_origin,
        principal,
    };
    if init.events_only {
        ws.on_upgrade(move |socket| handle_ws_events_only(socket, state.engine, compress))
    } else {
        ws.on_upgrade(move |socket| handle_ws_client(socket, state.engine, init))
    }
}

/// Lightweight event-only WebSocket handler (`/ws?mode=events`) used by `ClusterEventHub`
/// to observe session summary transitions across Hive nodes without loading or streaming
/// full session snapshots or per-token timeline patches.
async fn handle_ws_events_only(socket: WebSocket, engine: WorkbenchEngine, compress: bool) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = engine.subscribe_events();

    let build_frame = |eng: WorkbenchEngine| async move {
        tokio::task::spawn_blocking(move || {
            let gen_num = eng.sessions_generation();
            let list = eng.list_sessions_filtered(false);
            serde_json::to_string(&serde_json::json!({
                "type": "sessions_snapshot",
                "gen": gen_num,
                "sessions": list,
            }))
            .ok()
        })
        .await
        .ok()
        .flatten()
    };

    let mut last_payload = String::new();
    if let Some(initial) = build_frame(engine.clone()).await {
        last_payload = initial.clone();
        if ws_tx
            .send(encode_ws_outgoing(initial, compress))
            .await
            .is_err()
        {
            return;
        }
    }

    let mut keepalive = tokio::time::interval(Duration::from_secs(25));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = keepalive.tick().await;

    const EVENTS_DEBOUNCE: Duration = Duration::from_millis(250);

    loop {
        let mut dirty = false;
        tokio::select! {
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok((_, ev)) => {
                        dirty = matches!(
                            ev,
                            ServerEvent::SessionsChanged
                                | ServerEvent::WorkersUpdated { .. }
                                | ServerEvent::ApprovalRequested { .. }
                                | ServerEvent::ApprovalResolved { .. }
                                | ServerEvent::ElicitationRequested { .. }
                                | ServerEvent::ElicitationResolved { .. }
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        dirty = true;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = keepalive.tick() => {
                if ws_tx.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Ping(p))) => {
                        if ws_tx.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }

        if !dirty {
            continue;
        }
        // Coalesce bursty events (e.g. rapid worker/session mutations) into one compact frame.
        tokio::time::sleep(EVENTS_DEBOUNCE).await;
        while rx.try_recv().is_ok() {}

        if let Some(payload) = build_frame(engine.clone()).await
            && payload != last_payload
        {
            last_payload = payload.clone();
            if ws_tx
                .send(encode_ws_outgoing(payload, compress))
                .await
                .is_err()
            {
                break;
            }
        }
    }
}

pub(super) fn serialize_ws_event(ev: &ServerEvent, seq: u64) -> Option<String> {
    let mut val = serde_json::to_value(ev).ok()?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("_seq".to_owned(), serde_json::json!(seq));
    }
    serde_json::to_string(&val).ok()
}

pub(super) async fn handle_ws_client(
    socket: WebSocket,
    engine: WorkbenchEngine,
    init: WsInitParams,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = engine.subscribe_events();
    let mut subscribed_session: Option<String> = init.session_id;
    let mut last_opts = init.opts;
    let compress = init.compress;
    let prompt_origin = init.prompt_origin;
    let principal = init.principal;

    let init_sid = subscribed_session
        .clone()
        .unwrap_or_else(|| engine.active_session_id());
    let init_since = init.since_seq;
    let eng_init = engine.clone();
    if let Ok(Ok(frames)) = tokio::task::spawn_blocking(move || {
        eng_init.subscribe_session_with_options(&init_sid, init_since, last_opts)
    })
    .await
    {
        if let Some((_, ServerEvent::Snapshot { snapshot })) = frames.first() {
            subscribed_session = Some(snapshot.session_id.clone());
        } else if subscribed_session.is_none() {
            subscribed_session = Some(engine.active_session_id());
        }
        for (seq, ev) in frames {
            if let Some(json) = serialize_ws_event(&ev, seq)
                && ws_tx
                    .send(encode_ws_outgoing(json, compress))
                    .await
                    .is_err()
            {
                return;
            }
        }
    }

    const LAG_RESYNC_COOLDOWN: Duration = Duration::from_millis(1500);
    let mut last_lag_resync: Option<Instant> = None;

    loop {
        tokio::select! {
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok((seq, ev)) => {
                        let should_send = match &ev {
                            ServerEvent::SessionsChanged
                            | ServerEvent::HostChanged
                            | ServerEvent::ApprovalRequested { .. }
                            | ServerEvent::ApprovalResolved { .. }
                            | ServerEvent::ElicitationRequested { .. }
                            | ServerEvent::ElicitationResolved { .. }
                            | ServerEvent::Error { .. } => true,
                            ServerEvent::Snapshot { snapshot } => {
                                subscribed_session.as_deref() == Some(snapshot.session_id.as_str())
                            }
                            ServerEvent::TimelinePatches { session_id, .. }
                            | ServerEvent::WorkersUpdated { session_id, .. }
                            | ServerEvent::DraftUpdated { session_id, .. } => {
                                subscribed_session.as_deref() == Some(session_id.as_str())
                            }
                        };
                        if should_send
                            && let Some(json) = serialize_ws_event(&ev, seq)
                            && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Rate-limit full snapshot resyncs and run snapshot assembly on the
                        // blocking pool so a slow link never stalls Tokio workers or loops.
                        if last_lag_resync
                            .is_some_and(|prev| prev.elapsed() < LAG_RESYNC_COOLDOWN)
                        {
                            continue;
                        }
                        if let Some(sid) = subscribed_session.clone() {
                            last_lag_resync = Some(Instant::now());
                            let eng_lag = engine.clone();
                            let opts_lag = last_opts;
                            if let Ok(Ok((snap, snap_seq))) = tokio::task::spawn_blocking(move || {
                                eng_lag.open_or_get_session_with_options_with_seq(&sid, opts_lag)
                            })
                            .await
                                && let Some(json) = serialize_ws_event(
                                    &ServerEvent::Snapshot {
                                        snapshot: Box::new(snap),
                                    },
                                    snap_seq,
                                )
                                && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        match serde_json::from_str::<ClientCommand>(&txt) {
                            Ok(ClientCommand::Subscribe {
                                session_id,
                                since_seq,
                                limit_turns,
                                limit_items,
                                slim,
                            }) => {
                                subscribed_session = Some(session_id.clone());
                                let opts = SnapshotOptions {
                                    limit_turns,
                                    limit_items,
                                    slim,
                                };
                                last_opts = opts;
                                let eng_cmd = engine.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    eng_cmd.subscribe_session_with_options(&session_id, since_seq, opts)
                                })
                                .await;
                                match res {
                                    Ok(Ok(frames)) => {
                                        let mut failed = false;
                                        for (seq, ev) in frames {
                                            if let Some(json) = serialize_ws_event(&ev, seq)
                                                && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                                            {
                                                failed = true;
                                                break;
                                            }
                                        }
                                        if failed {
                                            break;
                                        }
                                    }
                                    Ok(Err(message)) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message,
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                    Err(err) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message: err.to_string(),
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                }
                            }
                            Ok(cmd) => {
                                let eng_cmd = engine.clone();
                                let ws_origin = prompt_origin.clone();
                                let ws_principal = principal.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    if let ClientCommand::ResolveApproval { ref session_id, .. } = cmd
                                        && !ws_principal.is_local_owner()
                                    {
                                        let bot_store = workbench_core::bots::BotStore::open_default();
                                        let src = bot_store
                                            .list()
                                            .into_iter()
                                            .find(|b| b.session_id.as_deref() == Some(session_id.as_str()))
                                            .map(|b| format!("bot:{}", b.id))
                                            .or_else(|| {
                                                eng_cmd
                                                    .list_sessions_filtered(true)
                                                    .into_iter()
                                                    .find(|s| s.id == *session_id)
                                                    .and_then(|s| s.source)
                                            });
                                        if !can_approve_session(&ws_principal, src.as_deref(), &bot_store) {
                                            return Err(format!(
                                                "principal `{}` is not authorized to approve actions on session `{session_id}`",
                                                ws_principal.canonical_id()
                                            ));
                                        }
                                    }
                                    eng_cmd.execute_command_with_origin(cmd, ws_origin)
                                })
                                .await;
                                match res {
                                    Ok(Ok(Some(direct_ev))) => {
                                        if let Some(json) = serialize_ws_event(&direct_ev, engine.current_seq())
                                            && ws_tx.send(Message::Text(json.into())).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Ok(Ok(None)) => {}
                                    Ok(Err(message)) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message,
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                    Err(err) => {
                                        let err_ev = ServerEvent::Error {
                                            session_id: subscribed_session.clone(),
                                            message: err.to_string(),
                                        };
                                        if let Ok(json) = serde_json::to_string(&err_ev) {
                                            let _ = ws_tx.send(Message::Text(json.into())).await;
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                let err_ev = ServerEvent::Error {
                                    session_id: subscribed_session.clone(),
                                    message: format!("invalid command JSON: {err}"),
                                };
                                if let Ok(json) = serde_json::to_string(&err_ev) {
                                    let _ = ws_tx.send(Message::Text(json.into())).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}
