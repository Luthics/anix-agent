//! Admin-gated streaming chunked cross-node filesystem endpoints (`/api/hive/fs/*`).
//!
//! Designed for constant `O(1)` memory regardless of file size (10 KB to 500+ MB):
//! - Hard per-chunk ceiling: `1 MiB` (`HIVE_FS_MAX_CHUNK_BYTES`).
//! - All endpoints enforce `resolve_principal` + `require_admin` (in addition to Hive Mesh
//!   `Action::ConfigAdmin` ACL enforcement at the `APQT/1` / Relay transport boundary).
//! - Uploads write into a same-directory `.anix-cp-<id>.part` staging file (`create_new`),
//!   support idempotent single-chunk retries, verify full incremental SHA-256 + byte size before
//!   atomic `rename`, and automatically reap abandoned `.part` files after 15 minutes.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::authz::{require_admin, resolve_principal};
use super::{AppState, TokenQuery, json_err};

/// Hard maximum chunk size accepted by `/api/hive/fs/read` and `/api/hive/fs/upload/chunk` (1 MiB).
pub const HIVE_FS_MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// Default streaming chunk size when `len` query param is omitted (512 KiB).
pub const HIVE_FS_DEFAULT_CHUNK_BYTES: usize = 512 * 1024;
/// Streaming buffer size for `/api/hive/fs/sha256` (256 KiB, constant `O(1)` memory).
const HIVE_FS_SHA256_BUF_BYTES: usize = 256 * 1024;
/// Maximum entries enumerated by `GET /api/hive/fs/stat?recursive=true` to bound memory.
const HIVE_FS_MAX_RECURSIVE_ENTRIES: usize = 10_000;
/// Maximum concurrent in-flight staging uploads per daemon.
const HIVE_FS_MAX_ACTIVE_UPLOADS: usize = 64;
/// Idle timeout after which abandoned staging uploads and their `.part` files are reaped.
pub(super) const HIVE_FS_UPLOAD_TTL: Duration = Duration::from_secs(15 * 60);

const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_lower(digest.as_slice())
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Resolve an incoming filesystem path string:
/// - rejects empty strings and NUL bytes;
/// - expands `~`, `~/...`, `~\...` against `$HOME` / `%USERPROFILE%`;
/// - keeps absolute paths verbatim; resolves relative paths against the daemon process cwd.
pub(super) fn resolve_hive_fs_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("path must not contain NUL bytes".to_owned());
    }
    if trimmed == "~" {
        return user_home_dir().ok_or_else(|| "unable to resolve home directory for `~`".to_owned());
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home =
            user_home_dir().ok_or_else(|| "unable to resolve home directory for `~/`".to_owned())?;
        return Ok(home.join(rest));
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() {
        Ok(p)
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| format!("unable to resolve current working directory: {e}"))?;
        Ok(cwd.join(p))
    }
}

fn metadata_mtime_unix(meta: &fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

fn metadata_unix_mode(meta: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn metadata_kind(meta: &fs::Metadata) -> &'static str {
    let ft = meta.file_type();
    if ft.is_file() {
        "file"
    } else if ft.is_dir() {
        "dir"
    } else if ft.is_symlink() {
        "symlink"
    } else {
        "other"
    }
}

/// One relative entry returned by `GET /api/hive/fs/stat?recursive=true`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct HiveFsStatEntry {
    pub rel_path: String,
    pub kind: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_unix: Option<i64>,
}

fn collect_recursive_entries(
    root: &Path,
    cur: &Path,
    rel_prefix: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<HiveFsStatEntry>,
) -> Result<(), String> {
    let rd = fs::read_dir(cur)
        .map_err(|e| format!("failed reading directory `{}`: {e}", cur.display()))?;
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("failed iterating `{}`: {e}", cur.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        children.push((name, entry.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in children {
        let rel_path = if rel_prefix.is_empty() {
            name.replace('\\', "/")
        } else {
            format!("{rel_prefix}/{}", name.replace('\\', "/"))
        };
        let lmeta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = lmeta.file_type();
        if ft.is_symlink() {
            let Ok(target_meta) = fs::metadata(&path) else {
                // Skip dangling symlinks cleanly.
                continue;
            };
            if target_meta.is_dir() {
                let Ok(canon) = fs::canonicalize(&path) else {
                    continue;
                };
                if !visited_dirs.insert(canon) {
                    // Symlink loop detected — skip cleanly.
                    continue;
                }
                if out.len() >= HIVE_FS_MAX_RECURSIVE_ENTRIES {
                    return Err(format!(
                        "directory `{}` exceeds recursive entry cap ({HIVE_FS_MAX_RECURSIVE_ENTRIES})",
                        root.display()
                    ));
                }
                out.push(HiveFsStatEntry {
                    rel_path: rel_path.clone(),
                    kind: "dir".to_owned(),
                    size: 0,
                    mode: metadata_unix_mode(&target_meta),
                    mtime_unix: metadata_mtime_unix(&target_meta),
                });
                collect_recursive_entries(root, &path, &rel_path, visited_dirs, out)?;
            } else if target_meta.is_file() {
                if out.len() >= HIVE_FS_MAX_RECURSIVE_ENTRIES {
                    return Err(format!(
                        "directory `{}` exceeds recursive entry cap ({HIVE_FS_MAX_RECURSIVE_ENTRIES})",
                        root.display()
                    ));
                }
                out.push(HiveFsStatEntry {
                    rel_path,
                    kind: "file".to_owned(),
                    size: target_meta.len(),
                    mode: metadata_unix_mode(&target_meta),
                    mtime_unix: metadata_mtime_unix(&target_meta),
                });
            }
            continue;
        }

        if ft.is_dir() {
            if let Ok(canon) = fs::canonicalize(&path)
                && !visited_dirs.insert(canon)
            {
                continue;
            }
            if out.len() >= HIVE_FS_MAX_RECURSIVE_ENTRIES {
                return Err(format!(
                    "directory `{}` exceeds recursive entry cap ({HIVE_FS_MAX_RECURSIVE_ENTRIES})",
                    root.display()
                ));
            }
            out.push(HiveFsStatEntry {
                rel_path: rel_path.clone(),
                kind: "dir".to_owned(),
                size: 0,
                mode: metadata_unix_mode(&lmeta),
                mtime_unix: metadata_mtime_unix(&lmeta),
            });
            collect_recursive_entries(root, &path, &rel_path, visited_dirs, out)?;
        } else if ft.is_file() {
            if out.len() >= HIVE_FS_MAX_RECURSIVE_ENTRIES {
                return Err(format!(
                    "directory `{}` exceeds recursive entry cap ({HIVE_FS_MAX_RECURSIVE_ENTRIES})",
                    root.display()
                ));
            }
            out.push(HiveFsStatEntry {
                rel_path,
                kind: "file".to_owned(),
                size: lmeta.len(),
                mode: metadata_unix_mode(&lmeta),
                mtime_unix: metadata_mtime_unix(&lmeta),
            });
        }
    }
    Ok(())
}

struct UploadSession {
    target_path: PathBuf,
    part_path: PathBuf,
    file: Option<File>,
    hasher: Sha256,
    written_bytes: u64,
    mode: Option<u32>,
    last_chunk: Option<(u64, usize, String)>,
    last_activity: Instant,
}

impl std::fmt::Debug for UploadSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadSession")
            .field("target_path", &self.target_path)
            .field("part_path", &self.part_path)
            .field("written_bytes", &self.written_bytes)
            .field("mode", &self.mode)
            .finish()
    }
}

/// Process-wide registry of in-flight streaming file uploads with bounded concurrency and
/// automatic stale `.part` file reclamation.
#[derive(Debug, Default)]
pub struct HiveFsUploadRegistry {
    sessions: StdMutex<HashMap<String, Arc<StdMutex<UploadSession>>>>,
}

impl HiveFsUploadRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reap any upload session idle for at least `ttl` and delete its staging `.part` file.
    pub(super) fn evict_expired_with_ttl(&self, now: Instant, ttl: Duration) -> usize {
        let stale: Vec<Arc<StdMutex<UploadSession>>> = {
            let Ok(mut map) = self.sessions.lock() else {
                return 0;
            };
            let mut expired_ids = Vec::new();
            for (id, arc) in map.iter() {
                if let Ok(sess) = arc.lock()
                    && now.saturating_duration_since(sess.last_activity) >= ttl
                {
                    expired_ids.push(id.clone());
                }
            }
            expired_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        let count = stale.len();
        for arc in stale {
            let part = {
                if let Ok(mut sess) = arc.lock() {
                    // Drop the open file handle before removing `.part` (required on Windows).
                    sess.file.take();
                    Some(sess.part_path.clone())
                } else {
                    None
                }
            };
            if let Some(p) = part {
                let _ = fs::remove_file(p);
            }
        }
        count
    }

    pub(super) fn evict_expired(&self, now: Instant) -> usize {
        self.evict_expired_with_ttl(now, HIVE_FS_UPLOAD_TTL)
    }

    #[cfg(test)]
    pub(super) fn active_count(&self) -> usize {
        self.sessions.lock().map(|m| m.len()).unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn backdate_last_activity(&self, id: &str, back_by: Duration) {
        if let Ok(map) = self.sessions.lock()
            && let Some(arc) = map.get(id)
            && let Ok(mut sess) = arc.lock()
            && let Some(past) = Instant::now().checked_sub(back_by)
        {
            sess.last_activity = past;
        }
    }
}

impl Drop for HiveFsUploadRegistry {
    fn drop(&mut self) {
        let all: Vec<Arc<StdMutex<UploadSession>>> = self
            .sessions
            .lock()
            .map(|mut m| m.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for arc in all {
            if let Ok(mut sess) = arc.lock() {
                sess.file.take();
                let _ = fs::remove_file(&sess.part_path);
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HiveFsStatQuery {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub recursive: Option<String>,
}

/// `GET /api/hive/fs/stat?path=<p>&recursive=<bool>` (Admin only).
pub(super) async fn api_hive_fs_stat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HiveFsStatQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem stat") {
        return resp;
    }
    let resolved = match resolve_hive_fs_path(&q.path) {
        Ok(p) => p,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let recursive = super::parse_bool_param(q.recursive.as_deref());

    let res = tokio::task::spawn_blocking(move || {
        let path_str = resolved.display().to_string();
        let meta = match fs::metadata(&resolved) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Distinguish a broken symlink from a truly missing path.
                if let Ok(lmeta) = fs::symlink_metadata(&resolved) {
                    return Ok::<serde_json::Value, (StatusCode, String)>(serde_json::json!({
                        "ok": true,
                        "exists": true,
                        "path": path_str,
                        "kind": metadata_kind(&lmeta),
                        "size": lmeta.len(),
                        "mode": metadata_unix_mode(&lmeta),
                        "mtime_unix": metadata_mtime_unix(&lmeta),
                    }));
                }
                return Ok(serde_json::json!({
                    "ok": true,
                    "exists": false,
                    "path": path_str,
                    "kind": "missing",
                    "size": 0u64,
                    "mode": serde_json::Value::Null,
                    "mtime_unix": serde_json::Value::Null,
                }));
            }
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("stat `{path_str}` failed: {e}"),
                ));
            }
        };

        let kind = metadata_kind(&meta);
        let mut payload = serde_json::json!({
            "ok": true,
            "exists": true,
            "path": path_str,
            "kind": kind,
            "size": if meta.is_file() { meta.len() } else { 0u64 },
            "mode": metadata_unix_mode(&meta),
            "mtime_unix": metadata_mtime_unix(&meta),
        });
        if recursive && meta.is_dir() {
            let mut visited = HashSet::new();
            if let Ok(canon) = fs::canonicalize(&resolved) {
                visited.insert(canon);
            }
            let mut entries = Vec::new();
            collect_recursive_entries(&resolved, &resolved, "", &mut visited, &mut entries)
                .map_err(|err| (StatusCode::PAYLOAD_TOO_LARGE, err))?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("entries".to_owned(), serde_json::json!(entries));
            }
        }
        Ok(payload)
    })
    .await;

    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err((code, msg))) => json_err(code, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HiveFsReadQuery {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub len: Option<usize>,
}

/// `GET /api/hive/fs/read?path=<p>&offset=<u64>&len=<usize>` (Admin only, raw binary chunk).
pub(super) async fn api_hive_fs_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HiveFsReadQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem read") {
        return resp;
    }
    let resolved = match resolve_hive_fs_path(&q.path) {
        Ok(p) => p,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let offset = q.offset;
    let clamped_len = q
        .len
        .unwrap_or(HIVE_FS_DEFAULT_CHUNK_BYTES)
        .clamp(1, HIVE_FS_MAX_CHUNK_BYTES);

    let res = tokio::task::spawn_blocking(move || {
        let meta = fs::metadata(&resolved).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                (
                    StatusCode::NOT_FOUND,
                    format!("file not found: `{}`", resolved.display()),
                )
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("stat `{}` failed: {e}", resolved.display()),
                )
            }
        })?;
        if !meta.is_file() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("path `{}` is not a regular file", resolved.display()),
            ));
        }
        let total_size = meta.len();
        let unix_mode = metadata_unix_mode(&meta);
        if offset > total_size {
            return Err((
                StatusCode::RANGE_NOT_SATISFIABLE,
                format!("offset {offset} exceeds file size {total_size}"),
            ));
        }
        if offset == total_size {
            return Ok((
                Vec::<u8>::new(),
                total_size,
                offset,
                EMPTY_SHA256_HEX.to_owned(),
                unix_mode,
                true,
            ));
        }

        let mut file = File::open(&resolved).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed opening `{}`: {e}", resolved.display()),
            )
        })?;
        file.seek(SeekFrom::Start(offset)).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed seeking `{}`: {e}", resolved.display()),
            )
        })?;

        let want = (total_size - offset).min(clamped_len as u64) as usize;
        let mut buf = vec![0u8; want];
        let mut filled = 0usize;
        while filled < want {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed reading `{}`: {e}", resolved.display()),
                    ));
                }
            }
        }
        buf.truncate(filled);
        let chunk_sha = sha256_hex(&buf);
        let eof = offset.saturating_add(filled as u64) >= total_size || filled == 0;
        Ok((buf, total_size, offset, chunk_sha, unix_mode, eof))
    })
    .await;

    match res {
        Ok(Ok((buf, total_size, off, chunk_sha, unix_mode, eof))) => {
            let chunk_len = buf.len();
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header("X-Anix-File-Size", total_size.to_string())
                .header("X-Anix-Chunk-Offset", off.to_string())
                .header("X-Anix-Chunk-Len", chunk_len.to_string())
                .header("X-Anix-Chunk-Sha256", chunk_sha)
                .header("X-Anix-Eof", if eof { "1" } else { "0" });
            if let Some(m) = unix_mode
                && let Ok(hv) = HeaderValue::from_str(&format!("{:04o}", m & 0o777))
            {
                builder = builder.header("X-Anix-File-Mode", hv);
            }
            builder.body(Body::from(buf)).unwrap_or_else(|_| {
                json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed building chunk response",
                )
            })
        }
        Ok(Err((code, msg))) => json_err(code, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HiveFsPathQuery {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub path: String,
}

/// `GET /api/hive/fs/sha256?path=<p>` (Admin only, streaming 256 KiB buffer).
pub(super) async fn api_hive_fs_sha256(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HiveFsPathQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem sha256") {
        return resp;
    }
    let resolved = match resolve_hive_fs_path(&q.path) {
        Ok(p) => p,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };

    let res = tokio::task::spawn_blocking(move || {
        let meta = fs::metadata(&resolved).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                (
                    StatusCode::NOT_FOUND,
                    format!("file not found: `{}`", resolved.display()),
                )
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("stat `{}` failed: {e}", resolved.display()),
                )
            }
        })?;
        if !meta.is_file() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("path `{}` is not a regular file", resolved.display()),
            ));
        }
        let mut file = File::open(&resolved).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed opening `{}`: {e}", resolved.display()),
            )
        })?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; HIVE_FS_SHA256_BUF_BYTES];
        let mut total = 0u64;
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    hasher.update(&buf[..n]);
                    total = total.saturating_add(n as u64);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed reading `{}`: {e}", resolved.display()),
                    ));
                }
            }
        }
        let digest = hex_lower(hasher.finalize().as_slice());
        Ok((resolved.display().to_string(), total, digest))
    })
    .await;

    match res {
        Ok(Ok((path, size, sha256))) => Json(serde_json::json!({
            "ok": true,
            "path": path,
            "size": size,
            "sha256": sha256,
        }))
        .into_response(),
        Ok(Err((code, msg))) => json_err(code, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct HiveFsMkdirRequest {
    pub path: String,
}

/// `POST /api/hive/fs/mkdir` (Admin only).
pub(super) async fn api_hive_fs_mkdir(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveFsMkdirRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem mkdir") {
        return resp;
    }
    let resolved = match resolve_hive_fs_path(&req.path) {
        Ok(p) => p,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let res = tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&resolved)
            .map_err(|e| format!("mkdir `{}` failed: {e}", resolved.display()))?;
        Ok::<String, String>(resolved.display().to_string())
    })
    .await;
    match res {
        Ok(Ok(path)) => Json(serde_json::json!({ "ok": true, "path": path })).into_response(),
        Ok(Err(err)) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct HiveFsUploadInitRequest {
    pub path: String,
    #[serde(default)]
    pub total_size: Option<u64>,
    #[serde(default)]
    pub mode: Option<u32>,
    #[serde(default)]
    pub mkdir_parents: bool,
}

/// `POST /api/hive/fs/upload/init` (Admin only): creates same-directory `.anix-cp-<id>.part`.
pub(super) async fn api_hive_fs_upload_init(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveFsUploadInitRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem upload init") {
        return resp;
    }
    let target_path = match resolve_hive_fs_path(&req.path) {
        Ok(p) => p,
        Err(err) => return json_err(StatusCode::BAD_REQUEST, err),
    };
    let _ = req.total_size;
    let uploads = Arc::clone(&state.hive_fs_uploads);
    let mkdir_parents = req.mkdir_parents;
    let mode = req.mode;

    let res = tokio::task::spawn_blocking(move || {
        let now = Instant::now();
        uploads.evict_expired(now);

        {
            let guard = uploads
                .sessions
                .lock()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "upload lock poisoned".to_owned()))?;
            if guard.len() >= HIVE_FS_MAX_ACTIVE_UPLOADS {
                return Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    format!(
                        "too many concurrent hive fs uploads (limit {HIVE_FS_MAX_ACTIVE_UPLOADS})"
                    ),
                ));
            }
        }

        if target_path.is_dir() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "destination `{}` is an existing directory",
                    target_path.display()
                ),
            ));
        }
        let Some(parent) = target_path.parent() else {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("destination `{}` has no parent directory", target_path.display()),
            ));
        };
        if mkdir_parents {
            fs::create_dir_all(parent).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed creating parent dir `{}`: {e}", parent.display()),
                )
            })?;
        } else if !parent.is_dir() {
            return Err((
                StatusCode::NOT_FOUND,
                format!("parent directory `{}` does not exist", parent.display()),
            ));
        }

        let upload_id = format!("up_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let part_path = parent.join(format!(".anix-cp-{upload_id}.part"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&part_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed creating staging file `{}`: {e}", part_path.display()),
            )
        })?;

        let sess = Arc::new(StdMutex::new(UploadSession {
            target_path: target_path.clone(),
            part_path: part_path.clone(),
            file: Some(file),
            hasher: Sha256::new(),
            written_bytes: 0,
            mode,
            last_chunk: None,
            last_activity: now,
        }));

        {
            let mut guard = uploads
                .sessions
                .lock()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "upload lock poisoned".to_owned()))?;
            if guard.len() >= HIVE_FS_MAX_ACTIVE_UPLOADS {
                drop(sess);
                let _ = fs::remove_file(&part_path);
                return Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    format!(
                        "too many concurrent hive fs uploads (limit {HIVE_FS_MAX_ACTIVE_UPLOADS})"
                    ),
                ));
            }
            guard.insert(upload_id.clone(), sess);
        }

        Ok((upload_id, target_path.display().to_string()))
    })
    .await;

    match res {
        Ok(Ok((upload_id, target_path))) => Json(serde_json::json!({
            "ok": true,
            "upload_id": upload_id,
            "target_path": target_path,
            "chunk_max_bytes": HIVE_FS_MAX_CHUNK_BYTES,
        }))
        .into_response(),
        Ok(Err((code, msg))) => json_err(code, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct HiveFsUploadChunkQuery {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub offset: u64,
}

/// `POST /api/hive/fs/upload/chunk?id=<upload_id>&offset=<u64>` (Admin only, raw binary chunk).
pub(super) async fn api_hive_fs_upload_chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HiveFsUploadChunkQuery>,
    body: Bytes,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem upload chunk") {
        return resp;
    }
    if body.len() > HIVE_FS_MAX_CHUNK_BYTES {
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "chunk size {} exceeds max {} bytes",
                body.len(),
                HIVE_FS_MAX_CHUNK_BYTES
            ),
        );
    }
    let expected_chunk_sha = headers
        .get("x-anix-chunk-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let upload_id = q.id.trim().to_owned();
    if upload_id.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing `id` query parameter");
    }
    let offset = q.offset;
    let uploads = Arc::clone(&state.hive_fs_uploads);

    let res = tokio::task::spawn_blocking(move || {
        let actual_chunk_sha = sha256_hex(&body);
        if let Some(ref exp) = expected_chunk_sha
            && !actual_chunk_sha.eq_ignore_ascii_case(exp)
        {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({
                    "ok": false,
                    "error": format!(
                        "chunk sha256 mismatch at offset {offset}: expected {exp}, got {actual_chunk_sha}"
                    ),
                }),
            ));
        }

        let sess_arc = {
            let guard = uploads.sessions.lock().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({"ok": false, "error": "upload lock poisoned"}),
                )
            })?;
            guard.get(&upload_id).cloned()
        };
        let Some(sess_arc) = sess_arc else {
            return Err((
                StatusCode::NOT_FOUND,
                serde_json::json!({
                    "ok": false,
                    "error": format!("upload session `{upload_id}` not found"),
                }),
            ));
        };

        let mut sess = sess_arc.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"ok": false, "error": "upload session lock poisoned"}),
            )
        })?;
        sess.last_activity = Instant::now();

        if offset == sess.written_bytes {
            let Some(ref mut file) = sess.file else {
                return Err((
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "ok": false,
                        "error": format!("upload `{upload_id}` is no longer writable"),
                        "written_bytes": sess.written_bytes,
                    }),
                ));
            };
            if !body.is_empty() {
                if let Err(e) = file.write_all(&body) {
                    // Close the handle so a partial write can never be silently appended later.
                    sess.file.take();
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        serde_json::json!({
                            "ok": false,
                            "error": format!("chunk write failed: {e}"),
                        }),
                    ));
                }
                sess.hasher.update(&body);
                sess.written_bytes = sess.written_bytes.saturating_add(body.len() as u64);
            }
            sess.last_chunk = Some((offset, body.len(), actual_chunk_sha));
            Ok(serde_json::json!({
                "ok": true,
                "upload_id": upload_id,
                "written_bytes": sess.written_bytes,
            }))
        } else if let Some((last_off, last_len, ref last_sha)) = sess.last_chunk
            && last_off == offset
            && last_len == body.len()
            && last_sha.eq_ignore_ascii_case(&actual_chunk_sha)
        {
            Ok(serde_json::json!({
                "ok": true,
                "upload_id": upload_id,
                "written_bytes": sess.written_bytes,
                "deduplicated": true,
            }))
        } else {
            Err((
                StatusCode::CONFLICT,
                serde_json::json!({
                    "ok": false,
                    "error": format!(
                        "unexpected chunk offset {offset} (expected {})",
                        sess.written_bytes
                    ),
                    "written_bytes": sess.written_bytes,
                }),
            ))
        }
    })
    .await;

    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err((code, val))) => (code, Json(val)).into_response(),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct HiveFsUploadFinishRequest {
    pub id: String,
    pub expected_sha256: String,
    pub expected_size: u64,
    #[serde(default)]
    pub mode: Option<u32>,
}

fn replace_file_atomically(part_path: &Path, target_path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::rename(part_path, target_path).map_err(|e| {
            format!(
                "atomic rename `{}` -> `{}` failed: {e}",
                part_path.display(),
                target_path.display()
            )
        })
    }
    #[cfg(not(unix))]
    {
        match fs::rename(part_path, target_path) {
            Ok(()) => Ok(()),
            Err(_) => {
                if target_path.exists() {
                    let _ = fs::remove_file(target_path);
                }
                fs::rename(part_path, target_path).map_err(|e| {
                    format!(
                        "atomic replace `{}` -> `{}` failed: {e}",
                        part_path.display(),
                        target_path.display()
                    )
                })
            }
        }
    }
}

/// `POST /api/hive/fs/upload/finish` (Admin only): verifies size + SHA-256, syncs, atomically renames.
pub(super) async fn api_hive_fs_upload_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    Json(req): Json<HiveFsUploadFinishRequest>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem upload finish") {
        return resp;
    }
    let upload_id = req.id.trim().to_owned();
    let expected_sha256 = req.expected_sha256.trim().to_owned();
    let expected_size = req.expected_size;
    let req_mode = req.mode;
    let uploads = Arc::clone(&state.hive_fs_uploads);

    let res = tokio::task::spawn_blocking(move || {
        let sess_arc = {
            let mut guard = uploads.sessions.lock().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "upload lock poisoned".to_owned(),
                )
            })?;
            guard.remove(&upload_id)
        };
        let Some(sess_arc) = sess_arc else {
            return Err((
                StatusCode::NOT_FOUND,
                format!("upload session `{upload_id}` not found"),
            ));
        };

        let (part_path, target_path, actual_size, actual_sha256, eff_mode) = {
            let mut sess = sess_arc.lock().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "upload session lock poisoned".to_owned(),
                )
            })?;
            if let Some(mut file) = sess.file.take() {
                if let Err(e) = file.flush().and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&sess.part_path);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed syncing staging file: {e}"),
                    ));
                }
                // `file` dropped here before chmod/rename/remove.
            }
            let digest = hex_lower(sess.hasher.clone().finalize().as_slice());
            (
                sess.part_path.clone(),
                sess.target_path.clone(),
                sess.written_bytes,
                digest,
                req_mode.or(sess.mode),
            )
        };

        if actual_size != expected_size || !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
            let _ = fs::remove_file(&part_path);
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "upload integrity mismatch: expected size={expected_size} sha256={expected_sha256}, got size={actual_size} sha256={actual_sha256}"
                ),
            ));
        }

        #[cfg(unix)]
        if let Some(m) = eff_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&part_path, fs::Permissions::from_mode(m & 0o777));
        }
        #[cfg(not(unix))]
        let _ = eff_mode;

        if let Err(err) = replace_file_atomically(&part_path, &target_path) {
            let _ = fs::remove_file(&part_path);
            return Err((StatusCode::INTERNAL_SERVER_ERROR, err));
        }

        Ok((target_path.display().to_string(), actual_size, actual_sha256))
    })
    .await;

    match res {
        Ok(Ok((path, bytes, sha256))) => Json(serde_json::json!({
            "ok": true,
            "path": path,
            "bytes": bytes,
            "sha256": sha256,
        }))
        .into_response(),
        Ok(Err((code, msg))) => json_err(code, msg),
        Err(err) => json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// `DELETE /api/hive/fs/upload/{id}` (Admin only, idempotent cleanup).
pub(super) async fn api_hive_fs_upload_abort(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(raw_id): AxumPath<String>,
    Query(q): Query<TokenQuery>,
) -> Response {
    let principal = match resolve_principal(&state, &headers, q.token.as_deref()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Err(resp) = require_admin(&principal, "hive filesystem upload abort") {
        return resp;
    }
    let upload_id = raw_id.trim().to_owned();
    let uploads = Arc::clone(&state.hive_fs_uploads);
    let aborted = tokio::task::spawn_blocking(move || {
        let sess_arc = uploads
            .sessions
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&upload_id));
        if let Some(arc) = sess_arc {
            if let Ok(mut sess) = arc.lock() {
                sess.file.take();
                let _ = fs::remove_file(&sess.part_path);
            }
            true
        } else {
            false
        }
    })
    .await
    .unwrap_or(false);

    Json(serde_json::json!({
        "ok": true,
        "id": raw_id,
        "aborted": aborted,
    }))
    .into_response()
}
