use super::*;

pub(super) async fn api_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiffQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Some(ref sid) = q.session_id
        && let Err(resp) = ensure_session_view(&state.engine, &principal, sid)
    {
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Some(ref sid) = q.session_id
        && let Err(resp) = ensure_session_view(&state.engine, &principal, sid)
    {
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
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Some(ref sid) = q.session_id
        && let Err(resp) = ensure_session_view(&state.engine, &principal, sid)
    {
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
