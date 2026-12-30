use super::*;

pub(super) struct WsInitParams {
    session_id: Option<String>,
    since_seq: Option<u64>,
    opts: SnapshotOptions,
    compress: bool,
    events_only: bool,
    prompt_origin: workbench_proto::PromptOrigin,
    principal: hive_auth::Principal,
}

fn ws_command_session_id(cmd: &ClientCommand) -> Option<&str> {
    match cmd {
        ClientCommand::Subscribe { session_id, .. }
        | ClientCommand::SendPrompt { session_id, .. }
        | ClientCommand::SteerQueued { session_id, .. }
        | ClientCommand::CancelQueued { session_id, .. }
        | ClientCommand::Interrupt { session_id, .. }
        | ClientCommand::ResolveApproval { session_id, .. }
        | ClientCommand::ResolveElicitation { session_id, .. }
        | ClientCommand::SetPolicy { session_id, .. }
        | ClientCommand::SetModel { session_id, .. }
        | ClientCommand::FocusWorker { session_id, .. }
        | ClientCommand::Compact { session_id, .. }
        | ClientCommand::RewindLeaf { session_id, .. }
        | ClientCommand::ForkLeaf { session_id, .. }
        | ClientCommand::SpawnWorker { session_id, .. }
        | ClientCommand::StopWorker { session_id, .. }
        | ClientCommand::RenameSession { session_id, .. }
        | ClientCommand::SetDraft { session_id, .. } => Some(session_id.as_str()),
        ClientCommand::RegisterPeer { .. } | ClientCommand::UnregisterPeer { .. } => None,
    }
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
    let view = workbench_proto::TimelineView::parse_opt(params.get("view").map(String::as_str));
    let limit_turns = if view == workbench_proto::TimelineView::BotPure {
        None
    } else {
        params
            .get("limit_turns")
            .and_then(|s| s.parse::<usize>().ok())
            .or(Some(30))
    };
    let limit_items = params
        .get("limit_items")
        .and_then(|s| s.parse::<usize>().ok())
        .or_else(|| {
            (view == workbench_proto::TimelineView::BotPure)
                .then_some(workbench_proto::DEFAULT_BOT_PURE_LIMIT_ITEMS)
        });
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
            view,
        },
        compress,
        events_only,
        prompt_origin,
        principal,
    };
    if init.events_only {
        let p = init.principal;
        ws.on_upgrade(move |socket| handle_ws_events_only(socket, state.engine, compress, p))
    } else {
        ws.on_upgrade(move |socket| handle_ws_client(socket, state, init))
    }
}

/// Lightweight event-only WebSocket handler (`/ws?mode=events`) used by `ClusterEventHub`
/// to observe session summary transitions across Hive nodes without loading or streaming
/// full session snapshots or per-token timeline patches.
async fn handle_ws_events_only(
    socket: WebSocket,
    engine: WorkbenchEngine,
    compress: bool,
    principal: hive_auth::Principal,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = engine.subscribe_events();

    let build_frame = |eng: WorkbenchEngine, p: hive_auth::Principal| async move {
        tokio::task::spawn_blocking(move || {
            let gen_num = eng.sessions_generation();
            let bots_gen_num = eng.bots_generation();
            let mut list = eng.list_sessions_filtered(false);
            if !p.is_admin() {
                let bot_store = workbench_core::bots::BotStore::open_default();
                list.retain(|s| can_view_session(&p, s.source.as_deref(), &bot_store));
            }
            serde_json::to_string(&serde_json::json!({
                "type": "sessions_snapshot",
                "gen": gen_num,
                "bots_gen": bots_gen_num,
                "sessions": list,
            }))
            .ok()
        })
        .await
        .ok()
        .flatten()
    };

    let mut last_payload = String::new();
    if let Some(initial) = build_frame(engine.clone(), principal.clone()).await {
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

        if let Some(payload) = build_frame(engine.clone(), principal.clone()).await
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
    state: AppState,
    init: WsInitParams,
) {
    let engine = state.engine.clone();
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut rx = engine.subscribe_events();
    let explicit_init_sid = init.session_id.is_some();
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
    let init_principal = principal.clone();
    let init_res = tokio::task::spawn_blocking(move || {
        if !init_principal.is_admin() {
            let bot_store = workbench_core::bots::BotStore::open_default();
            let src = resolve_session_source(&eng_init, &init_sid, &bot_store);
            if !can_view_session(&init_principal, src.as_deref(), &bot_store) {
                return Err(String::from("session not found"));
            }
        }
        eng_init.subscribe_session_with_options(&init_sid, init_since, last_opts)
    })
    .await;

    match init_res {
        Ok(Ok(frames)) => {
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
        Ok(Err(message)) => {
            subscribed_session = None;
            if explicit_init_sid {
                let err_ev = ServerEvent::Error {
                    session_id: None,
                    message,
                };
                if let Ok(json) = serde_json::to_string(&err_ev) {
                    let _ = ws_tx.send(Message::Text(json.into())).await;
                }
            }
        }
        Err(_) => {
            subscribed_session = None;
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
                            ServerEvent::SessionsChanged | ServerEvent::HostChanged => true,
                            ServerEvent::ApprovalRequested { session_id, .. }
                            | ServerEvent::ApprovalResolved { session_id, .. }
                            | ServerEvent::ElicitationRequested { session_id, .. }
                            | ServerEvent::ElicitationResolved { session_id, .. } => {
                                principal.is_admin()
                                    || subscribed_session.as_deref() == Some(session_id.as_str())
                            }
                            ServerEvent::Error { session_id, .. } => {
                                principal.is_admin()
                                    || session_id.is_none()
                                    || subscribed_session.as_deref() == session_id.as_deref()
                            }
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
                            && let Some(filtered_ev) =
                                workbench_proto::filter_server_event_for_view(ev, last_opts.view)
                            && let Some(json) = serialize_ws_event(&filtered_ev, seq)
                            && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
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
                                view,
                            }) => {
                                let opts = SnapshotOptions {
                                    limit_turns: if view == workbench_proto::TimelineView::BotPure {
                                        None
                                    } else {
                                        limit_turns
                                    },
                                    limit_items: limit_items.or_else(|| {
                                        (view == workbench_proto::TimelineView::BotPure)
                                            .then_some(workbench_proto::DEFAULT_BOT_PURE_LIMIT_ITEMS)
                                    }),
                                    slim,
                                    view,
                                };
                                let eng_cmd = engine.clone();
                                let sub_principal = principal.clone();
                                let req_sid = session_id.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    if !sub_principal.is_admin() {
                                        let bot_store = workbench_core::bots::BotStore::open_default();
                                        let src = resolve_session_source(&eng_cmd, &req_sid, &bot_store);
                                        if !can_view_session(&sub_principal, src.as_deref(), &bot_store) {
                                            return Err(String::from("session not found"));
                                        }
                                    }
                                    eng_cmd.subscribe_session_with_options(&req_sid, since_seq, opts)
                                })
                                .await;
                                match res {
                                    Ok(Ok(frames)) => {
                                        subscribed_session = Some(session_id);
                                        last_opts = opts;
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
                                            session_id: Some(session_id),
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
                            Ok(ClientCommand::SendPrompt {
                                session_id,
                                worker_id,
                                text,
                                media_ids,
                                local_media,
                                delivery,
                                visual_ui,
                                client_message_id,
                            }) => {
                                let bot_refs =
                                    resolve_bot_mention_refs(&state, &principal, &text).await;
                                let eng_cmd = engine.clone();
                                let ws_origin = prompt_origin.clone();
                                let ws_principal = principal.clone();
                                let message_id = client_message_id
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned);
                                if ws_origin.is_human() {
                                    super::bot_dream_runner::preempt_bot_dream_for_session(
                                        &state,
                                        &session_id,
                                    );
                                }
                                let res = tokio::task::spawn_blocking(move || {
                                    if !ws_principal.is_local_owner() && !ws_principal.is_admin() {
                                        let bot_store =
                                            workbench_core::bots::BotStore::open_default();
                                        let src = resolve_session_source(
                                            &eng_cmd,
                                            &session_id,
                                            &bot_store,
                                        );
                                        if !can_view_session(
                                            &ws_principal,
                                            src.as_deref(),
                                            &bot_store,
                                        ) {
                                            return Err(String::from("session not found"));
                                        }
                                    }
                                    eng_cmd
                                        .submit_prompt_tracked_with_refs(
                                            workbench_host::PromptSubmission {
                                                session_id,
                                                worker_id,
                                                text,
                                                media_ids,
                                                local_media,
                                                delivery,
                                                message_id,
                                                visual_ui,
                                            },
                                            ws_origin,
                                            bot_refs,
                                            ws_principal.is_admin(),
                                        )
                                        .map(|_| None)
                                })
                                .await;
                                match res {
                                    Ok(Ok(Some(direct_ev))) => {
                                        if let Some(json) = serialize_ws_event(&direct_ev, engine.current_seq())
                                            && ws_tx.send(encode_ws_outgoing(json, compress)).await.is_err()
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
                            Ok(cmd) => {
                                let eng_cmd = engine.clone();
                                let ws_origin = prompt_origin.clone();
                                let ws_principal = principal.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    if matches!(
                                        cmd,
                                        ClientCommand::RegisterPeer { .. }
                                            | ClientCommand::UnregisterPeer { .. }
                                    ) && !ws_principal.is_admin()
                                    {
                                        return Err(String::from(
                                            "administrator permission required to manage Hive peers",
                                        ));
                                    }
                                    if let Some(target_sid) = ws_command_session_id(&cmd)
                                        && !ws_principal.is_local_owner()
                                    {
                                        let bot_store = workbench_core::bots::BotStore::open_default();
                                        let src = resolve_session_source(&eng_cmd, target_sid, &bot_store);
                                        if matches!(cmd, ClientCommand::ResolveApproval { .. }) {
                                            if !can_approve_session(&ws_principal, src.as_deref(), &bot_store) {
                                                return Err(format!(
                                                    "principal `{}` is not authorized to approve actions on session `{target_sid}`",
                                                    ws_principal.canonical_id()
                                                ));
                                            }
                                        } else if !ws_principal.is_admin()
                                            && !can_view_session(&ws_principal, src.as_deref(), &bot_store)
                                        {
                                            return Err(String::from("session not found"));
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
