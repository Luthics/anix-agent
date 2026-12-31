//! Native streaming cross-node file transfer (`anix-agent hive cp <src> <dst>`).
//!
//! Supports all four transfer directions with constant `O(1)` memory, per-chunk SHA-256
//! verification, bounded retry with backoff on transient errors, and atomic `.part` commit:
//! - Local -> Remote (Push)
//! - Remote -> Local (Pull)
//! - Remote -> Remote (zero-local-temp-disk streaming relay between two peers)
//! - Local -> Local (atomic streaming copy with SHA-256 verification)

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use workbench_proto::{LocalHttpBytesResponse, LocalIpcError, local_http_ipc_bytes};

/// Minimum allowed `--chunk-kb` value (64 KiB).
pub const MIN_CHUNK_KB: usize = 64;
/// Maximum allowed `--chunk-kb` value (1024 KiB = 1 MiB, matching server cap).
pub const MAX_CHUNK_KB: usize = 1024;
/// Default streaming chunk size in KiB (512 KiB).
pub const DEFAULT_CHUNK_KB: usize = 512;

const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const CHUNK_RPC_TIMEOUT: Duration = Duration::from_secs(35);
const FINISH_OR_HASH_TIMEOUT: Duration = Duration::from_secs(65);
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(300),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];
const MAX_LOCAL_RECURSIVE_ENTRIES: usize = 10_000;

/// Parsed `hive cp` endpoint (`<path>` or `<node>:<path>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpEndpoint {
    Local(PathBuf),
    Remote { node: String, path: String },
}

/// Options for [`run_hive_cp`] / [`execute_hive_cp`].
#[derive(Debug, Clone)]
pub struct CpOptions {
    pub src: String,
    pub dst: String,
    pub recursive: bool,
    pub chunk_kb: usize,
    pub json: bool,
    pub quiet: bool,
    pub no_verify: bool,
    pub socket: Option<PathBuf>,
}

/// Per-file transfer record included in JSON output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CpFileReport {
    pub src: String,
    pub dst: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Structured summary returned by [`execute_hive_cp`] and printed on `--json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpSummary {
    pub ok: bool,
    pub direction: String,
    pub files_copied: usize,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
    pub throughput_mib_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub files: Vec<CpFileReport>,
}

/// Transport error classifying retryable network failures vs permanent errors.
#[derive(Debug, Clone)]
pub enum TransportError {
    Connect(String),
    Io(String),
    Other(String),
}

impl TransportError {
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Connect(_) | Self::Io(_))
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(s) | Self::Io(s) | Self::Other(s) => f.write_str(s),
        }
    }
}

/// Abstraction over the local `anix-agent` HTTP IPC transport (swappable in tests).
pub trait CpHttpTransport {
    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<LocalHttpBytesResponse, TransportError>;
}

/// Production transport talking to the local daemon's `host.web.sock` (Unix UDS / Windows loopback).
#[derive(Debug, Clone)]
pub struct LocalDaemonTransport {
    web_sock: PathBuf,
}

impl LocalDaemonTransport {
    pub fn new(web_sock: PathBuf) -> Self {
        Self { web_sock }
    }
}

impl CpHttpTransport for LocalDaemonTransport {
    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<LocalHttpBytesResponse, TransportError> {
        local_http_ipc_bytes(&self.web_sock, method, path, headers, body, timeout).map_err(|err| {
            match err {
                LocalIpcError::Connect(e) => TransportError::Connect(format!(
                    "cannot reach local `anix-agent daemon` at `{}` ({e}); start `anix-agent` or `anix-agent daemon` first",
                    self.web_sock.display()
                )),
                LocalIpcError::Io(e) => TransportError::Io(format!("IPC I/O error: {e}")),
                other => TransportError::Other(other.to_string()),
            }
        })
    }
}

/// Parse a `hive cp` endpoint string while avoiding Windows drive-letter ambiguity.
///
/// Only parses as `Remote { node, path }` when ALL hold:
/// - `raw` contains `:`
/// - prefix before first `:` has length `>= 2`
/// - prefix contains neither `/` nor `\` and every byte is `[A-Za-z0-9._-]`
/// - suffix after first `:` is non-empty
pub fn parse_cp_endpoint(raw: &str) -> CpEndpoint {
    if let Some((prefix, rest)) = raw.split_once(':')
        && prefix.len() >= 2
        && !prefix.contains('/')
        && !prefix.contains('\\')
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !rest.is_empty()
    {
        return CpEndpoint::Remote {
            node: prefix.to_owned(),
            path: rest.to_owned(),
        };
    }
    CpEndpoint::Local(PathBuf::from(raw))
}

fn has_trailing_sep(raw: &str) -> bool {
    raw.ends_with('/') || raw.ends_with('\\')
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn expand_local_tilde(p: &Path) -> PathBuf {
    let Some(s) = p.to_str() else {
        return p.to_path_buf();
    };
    if s == "~" {
        return user_home_dir().unwrap_or_else(|| p.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"))
        && let Some(home) = user_home_dir()
    {
        return home.join(rest);
    }
    p.to_path_buf()
}

fn percent_encode_component(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        let unreserved =
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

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
    hex_lower(Sha256::digest(data).as_slice())
}

fn remote_basename(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")?;
    Some(name.to_owned())
}

fn join_remote_path(base: &str, rel: &str) -> String {
    let use_backslash = base.contains('\\') && !base.contains('/');
    let sep = if use_backslash { '\\' } else { '/' };
    let clean_base = base.trim_end_matches(['/', '\\']);
    let clean_rel = rel.trim_start_matches(['/', '\\']);
    let norm_rel = if use_backslash {
        clean_rel.replace('/', "\\")
    } else {
        clean_rel.replace('\\', "/")
    };
    if clean_base.is_empty() {
        if base.starts_with('/') {
            format!("/{norm_rel}")
        } else {
            norm_rel
        }
    } else if norm_rel.is_empty() {
        clean_base.to_owned()
    } else {
        format!("{clean_base}{sep}{norm_rel}")
    }
}

fn validate_safe_rel_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return Err(format!("unsafe relative path from remote node: `{rel}`"));
    }
    let mut out = PathBuf::new();
    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return Err(format!(
                "path traversal component rejected in relative path `{rel}`"
            ));
        }
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        return Err(format!("empty relative path from remote node: `{rel}`"));
    }
    Ok(out)
}

fn local_unix_mode(meta: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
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

/// RAII cleanup guard that deletes a local `.anix-cp-*.part` staging file unless committed.
struct LocalPartGuard {
    path: PathBuf,
    committed: bool,
}

impl LocalPartGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for LocalPartGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// RAII cleanup guard that issues a best-effort `DELETE /api/hive/fs/upload/{id}` on abort.
struct RemoteUploadGuard<'a, T: CpHttpTransport + ?Sized> {
    ctx: &'a CpClient<'a, T>,
    node: String,
    upload_id: String,
    committed: bool,
}

impl<'a, T: CpHttpTransport + ?Sized> RemoteUploadGuard<'a, T> {
    fn new(ctx: &'a CpClient<'a, T>, node: &str, upload_id: String) -> Self {
        Self {
            ctx,
            node: node.to_owned(),
            upload_id,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl<T: CpHttpTransport + ?Sized> Drop for RemoteUploadGuard<'_, T> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.ctx.remote_upload_abort(&self.node, &self.upload_id);
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteStatEntry {
    rel_path: String,
    kind: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mode: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteStatResponse {
    exists: bool,
    #[serde(default)]
    path: String,
    kind: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mode: Option<u32>,
    #[serde(default)]
    entries: Vec<RemoteStatEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteSha256Response {
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteUploadInitResponse {
    upload_id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteUploadFinishResponse {
    bytes: u64,
    sha256: String,
}

struct RemoteChunkRead {
    bytes: Vec<u8>,
    file_size: u64,
    chunk_sha256: String,
    file_mode: Option<u32>,
    eof: bool,
}

#[derive(Debug, Clone)]
struct LocalDirEntry {
    rel_path: String,
    abs_path: PathBuf,
    is_dir: bool,
}

fn collect_local_recursive(
    root: &Path,
    cur: &Path,
    rel_prefix: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<LocalDirEntry>,
) -> Result<(), String> {
    let rd = fs::read_dir(cur)
        .map_err(|e| format!("failed reading local directory `{}`: {e}", cur.display()))?;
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
        let Ok(lmeta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = lmeta.file_type();
        let meta = if ft.is_symlink() {
            let Ok(tm) = fs::metadata(&path) else {
                continue;
            };
            tm
        } else {
            lmeta
        };

        if meta.is_dir() {
            if let Ok(canon) = fs::canonicalize(&path)
                && !visited_dirs.insert(canon)
            {
                continue;
            }
            if out.len() >= MAX_LOCAL_RECURSIVE_ENTRIES {
                return Err(format!(
                    "local directory `{}` exceeds recursive entry cap ({MAX_LOCAL_RECURSIVE_ENTRIES})",
                    root.display()
                ));
            }
            out.push(LocalDirEntry {
                rel_path: rel_path.clone(),
                abs_path: path.clone(),
                is_dir: true,
            });
            collect_local_recursive(root, &path, &rel_path, visited_dirs, out)?;
        } else if meta.is_file() {
            if out.len() >= MAX_LOCAL_RECURSIVE_ENTRIES {
                return Err(format!(
                    "local directory `{}` exceeds recursive entry cap ({MAX_LOCAL_RECURSIVE_ENTRIES})",
                    root.display()
                ));
            }
            out.push(LocalDirEntry {
                rel_path,
                abs_path: path,
                is_dir: false,
            });
        }
    }
    Ok(())
}

struct CpClient<'a, T: CpHttpTransport + ?Sized> {
    transport: &'a T,
    retry_backoffs: Vec<Duration>,
}

impl<'a, T: CpHttpTransport + ?Sized> CpClient<'a, T> {
    fn new(transport: &'a T, retry_backoffs: Vec<Duration>) -> Self {
        Self {
            transport,
            retry_backoffs,
        }
    }

    fn node_prefix(node: &str) -> String {
        format!("/api/nodes/{}/api/hive/fs", percent_encode_component(node))
    }

    fn is_transient_http(status: u16) -> bool {
        matches!(status, 502 | 503 | 504)
    }

    fn format_http_error(context: &str, resp: &LocalHttpBytesResponse) -> String {
        let text = String::from_utf8_lossy(&resp.body);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(msg) = v.get("error").and_then(|e| e.as_str())
        {
            return format!("{context}: HTTP {}: {msg}", resp.status);
        }
        let snippet = text.trim();
        if snippet.is_empty() {
            format!("{context}: HTTP {}", resp.status)
        } else {
            format!("{context}: HTTP {}: {snippet}", resp.status)
        }
    }

    fn request_with_retry(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
        allow_retry: bool,
    ) -> Result<LocalHttpBytesResponse, String> {
        let max_retries = if allow_retry {
            self.retry_backoffs.len()
        } else {
            0
        };
        let mut attempt = 0usize;
        loop {
            match self.transport.request(method, path, headers, body, timeout) {
                Ok(resp) => {
                    if attempt < max_retries && Self::is_transient_http(resp.status) {
                        std::thread::sleep(self.retry_backoffs[attempt]);
                        attempt += 1;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    if attempt < max_retries && err.is_retryable() {
                        std::thread::sleep(self.retry_backoffs[attempt]);
                        attempt += 1;
                        continue;
                    }
                    return Err(err.to_string());
                }
            }
        }
    }

    fn detect_self_node_id(&self) -> Result<Option<String>, String> {
        match self
            .transport
            .request("GET", "/api/hive/status", &[], None, STATUS_TIMEOUT)
        {
            Ok(resp) if resp.status == 200 => {
                let v: serde_json::Value = match serde_json::from_slice(&resp.body) {
                    Ok(v) => v,
                    Err(_) => return Ok(None),
                };
                let id = v
                    .pointer("/topology/node_id")
                    .or_else(|| v.get("node_id"))
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Ok(id)
            }
            Ok(_) => Ok(None),
            Err(TransportError::Connect(msg)) => Err(msg),
            Err(_) => Ok(None),
        }
    }

    fn remote_stat(
        &self,
        node: &str,
        path: &str,
        recursive: bool,
    ) -> Result<RemoteStatResponse, String> {
        let prefix = Self::node_prefix(node);
        let uri = format!(
            "{prefix}/stat?path={}&recursive={}",
            percent_encode_component(path),
            if recursive { "true" } else { "false" }
        );
        let resp = self.request_with_retry("GET", &uri, &[], None, CHUNK_RPC_TIMEOUT, true)?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote stat `{node}:{path}` failed"),
                &resp,
            ));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid JSON from remote stat `{node}:{path}`: {e}"))
    }

    fn remote_mkdir(&self, node: &str, path: &str) -> Result<(), String> {
        let prefix = Self::node_prefix(node);
        let uri = format!("{prefix}/mkdir");
        let payload = serde_json::json!({ "path": path }).to_string();
        let resp = self.request_with_retry(
            "POST",
            &uri,
            &[("Content-Type", "application/json")],
            Some(payload.as_bytes()),
            CHUNK_RPC_TIMEOUT,
            true,
        )?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote mkdir `{node}:{path}` failed"),
                &resp,
            ));
        }
        Ok(())
    }

    fn remote_sha256(&self, node: &str, path: &str) -> Result<RemoteSha256Response, String> {
        let prefix = Self::node_prefix(node);
        let uri = format!("{prefix}/sha256?path={}", percent_encode_component(path));
        let resp = self.request_with_retry("GET", &uri, &[], None, FINISH_OR_HASH_TIMEOUT, true)?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote sha256 `{node}:{path}` failed"),
                &resp,
            ));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid JSON from remote sha256 `{node}:{path}`: {e}"))
    }

    fn remote_read_chunk(
        &self,
        node: &str,
        path: &str,
        offset: u64,
        len: usize,
    ) -> Result<RemoteChunkRead, String> {
        let prefix = Self::node_prefix(node);
        let uri = format!(
            "{prefix}/read?path={}&offset={offset}&len={len}",
            percent_encode_component(path)
        );
        let resp = self.request_with_retry("GET", &uri, &[], None, CHUNK_RPC_TIMEOUT, true)?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote read `{node}:{path}` at offset {offset} failed"),
                &resp,
            ));
        }
        let file_size = resp
            .header("x-anix-file-size")
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| {
                format!("remote read `{node}:{path}` missing valid `X-Anix-File-Size` header")
            })?;
        if let Some(hdr_off) = resp
            .header("x-anix-chunk-offset")
            .and_then(|s| s.parse::<u64>().ok())
            && hdr_off != offset
        {
            return Err(format!(
                "remote read `{node}:{path}` offset mismatch: requested {offset}, got {hdr_off}"
            ));
        }
        if let Some(hdr_len) = resp
            .header("x-anix-chunk-len")
            .and_then(|s| s.parse::<usize>().ok())
            && hdr_len != resp.body.len()
        {
            return Err(format!(
                "remote read `{node}:{path}` chunk length mismatch: header {hdr_len}, body {}",
                resp.body.len()
            ));
        }
        let expected_sha = resp
            .header("x-anix-chunk-sha256")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("remote read `{node}:{path}` missing `X-Anix-Chunk-Sha256` header")
            })?
            .to_owned();
        let actual_sha = sha256_hex(&resp.body);
        if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
            return Err(format!(
                "chunk sha256 mismatch reading `{node}:{path}` at offset {offset}: expected {expected_sha}, got {actual_sha}"
            ));
        }
        let file_mode = resp
            .header("x-anix-file-mode")
            .and_then(|s| u32::from_str_radix(s.trim(), 8).ok());
        let eof = resp.header("x-anix-eof").is_some_and(|s| s.trim() == "1");
        Ok(RemoteChunkRead {
            bytes: resp.body,
            file_size,
            chunk_sha256: actual_sha,
            file_mode,
            eof,
        })
    }

    fn remote_upload_init(
        &self,
        node: &str,
        dst_path: &str,
        total_size: Option<u64>,
        mode: Option<u32>,
        mkdir_parents: bool,
    ) -> Result<String, String> {
        let prefix = Self::node_prefix(node);
        let uri = format!("{prefix}/upload/init");
        let payload = serde_json::json!({
            "path": dst_path,
            "total_size": total_size,
            "mode": mode,
            "mkdir_parents": mkdir_parents,
        })
        .to_string();
        let resp = self.request_with_retry(
            "POST",
            &uri,
            &[("Content-Type", "application/json")],
            Some(payload.as_bytes()),
            CHUNK_RPC_TIMEOUT,
            true,
        )?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote upload/init `{node}:{dst_path}` failed"),
                &resp,
            ));
        }
        let parsed: RemoteUploadInitResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid JSON from upload/init `{node}:{dst_path}`: {e}"))?;
        Ok(parsed.upload_id)
    }

    fn remote_upload_chunk(
        &self,
        node: &str,
        upload_id: &str,
        offset: u64,
        chunk: &[u8],
        chunk_sha256: &str,
    ) -> Result<(), String> {
        let prefix = Self::node_prefix(node);
        let uri = format!(
            "{prefix}/upload/chunk?id={}&offset={offset}",
            percent_encode_component(upload_id)
        );
        let resp = self.request_with_retry(
            "POST",
            &uri,
            &[
                ("Content-Type", "application/octet-stream"),
                ("X-Anix-Chunk-Sha256", chunk_sha256),
            ],
            Some(chunk),
            CHUNK_RPC_TIMEOUT,
            true,
        )?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote upload/chunk `{node}` (id={upload_id}, offset={offset}) failed"),
                &resp,
            ));
        }
        Ok(())
    }

    fn remote_upload_finish(
        &self,
        node: &str,
        upload_id: &str,
        expected_sha256: &str,
        expected_size: u64,
        mode: Option<u32>,
    ) -> Result<RemoteUploadFinishResponse, String> {
        let prefix = Self::node_prefix(node);
        let uri = format!("{prefix}/upload/finish");
        let payload = serde_json::json!({
            "id": upload_id,
            "expected_sha256": expected_sha256,
            "expected_size": expected_size,
            "mode": mode,
        })
        .to_string();
        let resp = self.request_with_retry(
            "POST",
            &uri,
            &[("Content-Type", "application/json")],
            Some(payload.as_bytes()),
            FINISH_OR_HASH_TIMEOUT,
            false,
        )?;
        if resp.status != 200 {
            return Err(Self::format_http_error(
                &format!("remote upload/finish `{node}` (id={upload_id}) failed"),
                &resp,
            ));
        }
        let parsed: RemoteUploadFinishResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid JSON from upload/finish `{node}`: {e}"))?;
        if parsed.bytes != expected_size || !parsed.sha256.eq_ignore_ascii_case(expected_sha256) {
            return Err(format!(
                "remote upload/finish verification mismatch on `{node}`: expected {expected_size}/{expected_sha256}, got {}/{}",
                parsed.bytes, parsed.sha256
            ));
        }
        Ok(parsed)
    }

    fn remote_upload_abort(&self, node: &str, upload_id: &str) -> Result<(), String> {
        let prefix = Self::node_prefix(node);
        let uri = format!("{prefix}/upload/{}", percent_encode_component(upload_id));
        let _ = self.request_with_retry("DELETE", &uri, &[], None, STATUS_TIMEOUT, false);
        Ok(())
    }

    fn push_single_file(
        &self,
        src_path: &Path,
        dst_node: &str,
        dst_path: &str,
        chunk_bytes: usize,
        mkdir_parents: bool,
    ) -> Result<CpFileReport, String> {
        let meta = fs::metadata(src_path)
            .map_err(|e| format!("cannot stat local source `{}`: {e}", src_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "local source `{}` is not a regular file",
                src_path.display()
            ));
        }
        let total_size = meta.len();
        let mode = local_unix_mode(&meta);

        let mut file = File::open(src_path)
            .map_err(|e| format!("cannot open local source `{}`: {e}", src_path.display()))?;

        let upload_id = self.remote_upload_init(
            dst_node,
            dst_path,
            Some(total_size),
            mode,
            mkdir_parents,
        )?;
        let mut guard = RemoteUploadGuard::new(self, dst_node, upload_id.clone());

        let mut buf = vec![0u8; chunk_bytes];
        let mut file_hasher = Sha256::new();
        let mut offset = 0u64;

        loop {
            let n = read_full_chunk(&mut file, &mut buf)
                .map_err(|e| format!("failed reading `{}`: {e}", src_path.display()))?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            let chunk_sha = sha256_hex(slice);
            file_hasher.update(slice);
            self.remote_upload_chunk(dst_node, &upload_id, offset, slice, &chunk_sha)?;
            offset = offset.saturating_add(n as u64);
        }

        let final_sha = hex_lower(file_hasher.finalize().as_slice());
        self.remote_upload_finish(dst_node, &upload_id, &final_sha, offset, mode)?;
        guard.commit();

        Ok(CpFileReport {
            src: src_path.display().to_string(),
            dst: format!("{dst_node}:{dst_path}"),
            bytes: offset,
            sha256: final_sha,
        })
    }

    fn pull_single_file(
        &self,
        src_node: &str,
        src_path: &str,
        dst_path: &Path,
        chunk_bytes: usize,
        no_verify: bool,
        mkdir_parents: bool,
    ) -> Result<CpFileReport, String> {
        if dst_path.is_dir() {
            return Err(format!(
                "local destination `{}` is an existing directory",
                dst_path.display()
            ));
        }
        let parent = dst_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if mkdir_parents {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed creating local directory `{}`: {e}",
                    parent.display()
                )
            })?;
        } else if !parent.is_dir() {
            return Err(format!(
                "local parent directory `{}` does not exist",
                parent.display()
            ));
        }

        let part_id = &Uuid::new_v4().simple().to_string()[..16];
        let part_path = parent.join(format!(".anix-cp-{part_id}.part"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut part_file = opts.open(&part_path).map_err(|e| {
            format!(
                "failed creating local staging file `{}`: {e}",
                part_path.display()
            )
        })?;
        let mut guard = LocalPartGuard::new(part_path.clone());

        let mut file_hasher = Sha256::new();
        let mut offset = 0u64;
        let mut file_mode: Option<u32> = None;

        loop {
            let chunk = self.remote_read_chunk(src_node, src_path, offset, chunk_bytes)?;
            if file_mode.is_none() {
                file_mode = chunk.file_mode;
            }
            if !chunk.bytes.is_empty() {
                part_file.write_all(&chunk.bytes).map_err(|e| {
                    format!(
                        "failed writing local staging file `{}`: {e}",
                        part_path.display()
                    )
                })?;
                file_hasher.update(&chunk.bytes);
                offset = offset.saturating_add(chunk.bytes.len() as u64);
            }
            if chunk.eof {
                break;
            }
            if chunk.bytes.is_empty() {
                if offset >= chunk.file_size {
                    break;
                }
                return Err(format!(
                    "remote read `{src_node}:{src_path}` returned empty non-EOF chunk at offset {offset}"
                ));
            }
        }

        part_file
            .flush()
            .and_then(|()| part_file.sync_all())
            .map_err(|e| format!("failed syncing staging file `{}`: {e}", part_path.display()))?;
        drop(part_file);

        let local_sha = hex_lower(file_hasher.finalize().as_slice());

        if !no_verify {
            let remote_hash = self.remote_sha256(src_node, src_path)?;
            if remote_hash.size != offset || !remote_hash.sha256.eq_ignore_ascii_case(&local_sha) {
                return Err(format!(
                    "post-pull SHA-256 verification failed for `{src_node}:{src_path}` (source may have changed during transfer): local {offset}/{local_sha}, remote {}/{}",
                    remote_hash.size, remote_hash.sha256
                ));
            }
        }

        #[cfg(unix)]
        if let Some(m) = file_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&part_path, fs::Permissions::from_mode(m & 0o777));
        }

        replace_file_atomically(&part_path, dst_path)?;
        guard.commit();

        Ok(CpFileReport {
            src: format!("{src_node}:{src_path}"),
            dst: dst_path.display().to_string(),
            bytes: offset,
            sha256: local_sha,
        })
    }

    fn remote_to_remote_single_file(
        &self,
        src_node: &str,
        src_path: &str,
        src_size_hint: Option<u64>,
        src_mode_hint: Option<u32>,
        dst_node: &str,
        dst_path: &str,
        chunk_bytes: usize,
        no_verify: bool,
        mkdir_parents: bool,
    ) -> Result<CpFileReport, String> {
        let upload_id = self.remote_upload_init(
            dst_node,
            dst_path,
            src_size_hint,
            src_mode_hint,
            mkdir_parents,
        )?;
        let mut guard = RemoteUploadGuard::new(self, dst_node, upload_id.clone());

        let mut stream_hasher = Sha256::new();
        let mut offset = 0u64;
        let mut file_mode = src_mode_hint;

        loop {
            let chunk = self.remote_read_chunk(src_node, src_path, offset, chunk_bytes)?;
            if file_mode.is_none() {
                file_mode = chunk.file_mode;
            }
            if !chunk.bytes.is_empty() {
                stream_hasher.update(&chunk.bytes);
                self.remote_upload_chunk(
                    dst_node,
                    &upload_id,
                    offset,
                    &chunk.bytes,
                    &chunk.chunk_sha256,
                )?;
                offset = offset.saturating_add(chunk.bytes.len() as u64);
            }
            if chunk.eof {
                break;
            }
            if chunk.bytes.is_empty() {
                if offset >= chunk.file_size {
                    break;
                }
                return Err(format!(
                    "remote read `{src_node}:{src_path}` returned empty non-EOF chunk at offset {offset}"
                ));
            }
        }

        let stream_sha = hex_lower(stream_hasher.finalize().as_slice());

        if !no_verify {
            let src_hash = self.remote_sha256(src_node, src_path)?;
            if src_hash.size != offset || !src_hash.sha256.eq_ignore_ascii_case(&stream_sha) {
                return Err(format!(
                    "source SHA-256 verification failed for `{src_node}:{src_path}` before committing `{dst_node}:{dst_path}`: streamed {offset}/{stream_sha}, remote {}/{}",
                    src_hash.size, src_hash.sha256
                ));
            }
        }

        self.remote_upload_finish(dst_node, &upload_id, &stream_sha, offset, file_mode)?;
        guard.commit();

        Ok(CpFileReport {
            src: format!("{src_node}:{src_path}"),
            dst: format!("{dst_node}:{dst_path}"),
            bytes: offset,
            sha256: stream_sha,
        })
    }
}

fn read_full_chunk(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn copy_local_single_file(
    src_path: &Path,
    dst_path: &Path,
    chunk_bytes: usize,
    mkdir_parents: bool,
) -> Result<CpFileReport, String> {
    let meta = fs::metadata(src_path)
        .map_err(|e| format!("cannot stat local source `{}`: {e}", src_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "local source `{}` is not a regular file",
            src_path.display()
        ));
    }
    if dst_path.is_dir() {
        return Err(format!(
            "local destination `{}` is an existing directory",
            dst_path.display()
        ));
    }
    if let (Ok(sc), Ok(dc)) = (fs::canonicalize(src_path), fs::canonicalize(dst_path))
        && sc == dc
    {
        return Err(format!(
            "source and destination refer to the same file (`{}`)",
            src_path.display()
        ));
    }

    let parent = dst_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if mkdir_parents {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating directory `{}`: {e}", parent.display()))?;
    } else if !parent.is_dir() {
        return Err(format!(
            "local parent directory `{}` does not exist",
            parent.display()
        ));
    }

    let mode = local_unix_mode(&meta);
    let mut reader = File::open(src_path)
        .map_err(|e| format!("cannot open local source `{}`: {e}", src_path.display()))?;

    let part_id = &Uuid::new_v4().simple().to_string()[..16];
    let part_path = parent.join(format!(".anix-cp-{part_id}.part"));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut writer = opts.open(&part_path).map_err(|e| {
        format!(
            "failed creating local staging file `{}`: {e}",
            part_path.display()
        )
    })?;
    let mut guard = LocalPartGuard::new(part_path.clone());

    let mut buf = vec![0u8; chunk_bytes];
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let n = read_full_chunk(&mut reader, &mut buf)
            .map_err(|e| format!("failed reading `{}`: {e}", src_path.display()))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("failed writing `{}`: {e}", part_path.display()))?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }

    writer
        .flush()
        .and_then(|()| writer.sync_all())
        .map_err(|e| format!("failed syncing `{}`: {e}", part_path.display()))?;
    drop(writer);

    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&part_path, fs::Permissions::from_mode(m & 0o777));
    }
    #[cfg(not(unix))]
    let _ = mode;

    replace_file_atomically(&part_path, dst_path)?;
    guard.commit();

    let sha256 = if total == 0 {
        EMPTY_SHA256_HEX.to_owned()
    } else {
        hex_lower(hasher.finalize().as_slice())
    };

    Ok(CpFileReport {
        src: src_path.display().to_string(),
        dst: dst_path.display().to_string(),
        bytes: total,
        sha256,
    })
}

/// Execute a `hive cp` transfer against an injectable [`CpHttpTransport`].
pub fn execute_hive_cp_with_transport<T: CpHttpTransport + ?Sized>(
    opts: &CpOptions,
    transport: &T,
    retry_backoffs: Vec<Duration>,
) -> Result<CpSummary, String> {
    if !(MIN_CHUNK_KB..=MAX_CHUNK_KB).contains(&opts.chunk_kb) {
        return Err(format!(
            "`--chunk-kb` must be between {MIN_CHUNK_KB} and {MAX_CHUNK_KB}, got {}",
            opts.chunk_kb
        ));
    }
    let chunk_bytes = opts.chunk_kb * 1024;
    let started = Instant::now();

    let src_trailing = has_trailing_sep(&opts.src);
    let dst_trailing = has_trailing_sep(&opts.dst);
    let mut src_ep = parse_cp_endpoint(&opts.src);
    let mut dst_ep = parse_cp_endpoint(&opts.dst);

    let client = CpClient::new(transport, retry_backoffs);

    // Self-node optimization: if either endpoint references this daemon's own node_id, handle locally.
    if matches!(src_ep, CpEndpoint::Remote { .. }) || matches!(dst_ep, CpEndpoint::Remote { .. }) {
        if let Some(self_id) = client.detect_self_node_id()? {
            if let CpEndpoint::Remote { node, path } = &src_ep
                && node == &self_id
            {
                src_ep = CpEndpoint::Local(expand_local_tilde(Path::new(path)));
            }
            if let CpEndpoint::Remote { node, path } = &dst_ep
                && node == &self_id
            {
                dst_ep = CpEndpoint::Local(expand_local_tilde(Path::new(path)));
            }
        }
    }

    if let CpEndpoint::Local(p) = &mut src_ep {
        *p = expand_local_tilde(p);
    }
    if let CpEndpoint::Local(p) = &mut dst_ep {
        *p = expand_local_tilde(p);
    }

    let mut files: Vec<CpFileReport> = Vec::new();

    let direction = match (src_ep, dst_ep) {
        (CpEndpoint::Local(src_path), CpEndpoint::Remote { node: dst_node, path: dst_raw }) => {
            let src_meta = fs::metadata(&src_path).map_err(|e| {
                format!("cannot stat local source `{}`: {e}", src_path.display())
            })?;
            if src_meta.is_dir() {
                if !opts.recursive {
                    return Err(format!(
                        "source `{}` is a directory; pass `-r` / `--recursive` to copy directories",
                        src_path.display()
                    ));
                }
                let dst_stat = client.remote_stat(&dst_node, &dst_raw, false)?;
                if dst_stat.exists && dst_stat.kind != "dir" {
                    return Err(format!(
                        "cannot copy directory `{}` over existing non-directory `{dst_node}:{dst_raw}`",
                        src_path.display()
                    ));
                }
                let dst_root = if dst_stat.exists && dst_stat.kind == "dir" && !src_trailing {
                    let base = src_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| {
                            format!("cannot determine directory name of `{}`", src_path.display())
                        })?;
                    join_remote_path(&dst_raw, base)
                } else {
                    dst_raw.trim_end_matches(['/', '\\']).to_owned()
                };
                client.remote_mkdir(&dst_node, &dst_root)?;

                let mut visited = HashSet::new();
                if let Ok(canon) = fs::canonicalize(&src_path) {
                    visited.insert(canon);
                }
                let mut entries = Vec::new();
                collect_local_recursive(&src_path, &src_path, "", &mut visited, &mut entries)?;

                for entry in entries.iter().filter(|e| e.is_dir) {
                    let target_dir = join_remote_path(&dst_root, &entry.rel_path);
                    client.remote_mkdir(&dst_node, &target_dir)?;
                }
                for entry in entries.iter().filter(|e| !e.is_dir) {
                    let target_file = join_remote_path(&dst_root, &entry.rel_path);
                    let rep = client.push_single_file(
                        &entry.abs_path,
                        &dst_node,
                        &target_file,
                        chunk_bytes,
                        true,
                    )?;
                    files.push(rep);
                }
            } else {
                let dst_stat = client.remote_stat(&dst_node, &dst_raw, false)?;
                let (dst_file, mkdir_parents) =
                    if (dst_stat.exists && dst_stat.kind == "dir") || dst_trailing {
                        let fname = src_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .ok_or_else(|| {
                                format!("cannot determine file name of `{}`", src_path.display())
                            })?;
                        (join_remote_path(&dst_raw, fname), dst_trailing && !dst_stat.exists)
                    } else {
                        (dst_raw, false)
                    };
                let rep = client.push_single_file(
                    &src_path,
                    &dst_node,
                    &dst_file,
                    chunk_bytes,
                    mkdir_parents,
                )?;
                files.push(rep);
            }
            "local->remote".to_owned()
        }

        (CpEndpoint::Remote { node: src_node, path: src_raw }, CpEndpoint::Local(dst_path)) => {
            let src_stat = client.remote_stat(&src_node, &src_raw, opts.recursive)?;
            if !src_stat.exists {
                return Err(format!("remote source `{src_node}:{src_raw}` does not exist"));
            }
            if src_stat.kind == "dir" {
                if !opts.recursive {
                    return Err(format!(
                        "remote source `{src_node}:{src_raw}` is a directory; pass `-r` / `--recursive` to copy directories"
                    ));
                }
                if dst_path.exists() && !dst_path.is_dir() {
                    return Err(format!(
                        "cannot copy directory `{src_node}:{src_raw}` over existing non-directory `{}`",
                        dst_path.display()
                    ));
                }
                let dst_root = if dst_path.is_dir() && !src_trailing {
                    let base = remote_basename(&src_raw).ok_or_else(|| {
                        format!("cannot determine directory name of `{src_node}:{src_raw}`")
                    })?;
                    dst_path.join(base)
                } else {
                    dst_path
                };
                fs::create_dir_all(&dst_root).map_err(|e| {
                    format!(
                        "failed creating destination directory `{}`: {e}",
                        dst_root.display()
                    )
                })?;

                let src_base = if !src_stat.path.is_empty() {
                    src_stat.path.as_str()
                } else {
                    src_raw.as_str()
                };
                for entry in src_stat.entries.iter().filter(|e| e.kind == "dir") {
                    let rel = validate_safe_rel_path(&entry.rel_path)?;
                    fs::create_dir_all(dst_root.join(rel)).map_err(|e| {
                        format!(
                            "failed creating local subdirectory `{}`: {e}",
                            entry.rel_path
                        )
                    })?;
                }
                for entry in src_stat.entries.iter().filter(|e| e.kind == "file") {
                    let rel = validate_safe_rel_path(&entry.rel_path)?;
                    let remote_file = join_remote_path(src_base, &entry.rel_path);
                    let local_file = dst_root.join(rel);
                    let rep = client.pull_single_file(
                        &src_node,
                        &remote_file,
                        &local_file,
                        chunk_bytes,
                        opts.no_verify,
                        true,
                    )?;
                    files.push(rep);
                }
            } else if src_stat.kind == "file" {
                let (dst_file, mkdir_parents) = if dst_path.is_dir() || dst_trailing {
                    let fname = remote_basename(&src_raw).ok_or_else(|| {
                        format!("cannot determine file name of `{src_node}:{src_raw}`")
                    })?;
                    let needs_dir = dst_trailing && !dst_path.exists();
                    (dst_path.join(fname), needs_dir)
                } else {
                    (dst_path, false)
                };
                let rep = client.pull_single_file(
                    &src_node,
                    &src_raw,
                    &dst_file,
                    chunk_bytes,
                    opts.no_verify,
                    mkdir_parents,
                )?;
                files.push(rep);
            } else {
                return Err(format!(
                    "remote source `{src_node}:{src_raw}` has unsupported type `{}`",
                    src_stat.kind
                ));
            }
            "remote->local".to_owned()
        }

        (
            CpEndpoint::Remote { node: src_node, path: src_raw },
            CpEndpoint::Remote { node: dst_node, path: dst_raw },
        ) => {
            let src_stat = client.remote_stat(&src_node, &src_raw, opts.recursive)?;
            if !src_stat.exists {
                return Err(format!("remote source `{src_node}:{src_raw}` does not exist"));
            }
            if src_stat.kind == "dir" {
                if !opts.recursive {
                    return Err(format!(
                        "remote source `{src_node}:{src_raw}` is a directory; pass `-r` / `--recursive` to copy directories"
                    ));
                }
                let dst_stat = client.remote_stat(&dst_node, &dst_raw, false)?;
                if dst_stat.exists && dst_stat.kind != "dir" {
                    return Err(format!(
                        "cannot copy directory `{src_node}:{src_raw}` over existing non-directory `{dst_node}:{dst_raw}`"
                    ));
                }
                let dst_root = if dst_stat.exists && dst_stat.kind == "dir" && !src_trailing {
                    let base = remote_basename(&src_raw).ok_or_else(|| {
                        format!("cannot determine directory name of `{src_node}:{src_raw}`")
                    })?;
                    join_remote_path(&dst_raw, &base)
                } else {
                    dst_raw.trim_end_matches(['/', '\\']).to_owned()
                };
                client.remote_mkdir(&dst_node, &dst_root)?;

                let src_base = if !src_stat.path.is_empty() {
                    src_stat.path.as_str()
                } else {
                    src_raw.as_str()
                };
                for entry in src_stat.entries.iter().filter(|e| e.kind == "dir") {
                    let _ = validate_safe_rel_path(&entry.rel_path)?;
                    let dst_dir = join_remote_path(&dst_root, &entry.rel_path);
                    client.remote_mkdir(&dst_node, &dst_dir)?;
                }
                for entry in src_stat.entries.iter().filter(|e| e.kind == "file") {
                    let _ = validate_safe_rel_path(&entry.rel_path)?;
                    let remote_src_file = join_remote_path(src_base, &entry.rel_path);
                    let remote_dst_file = join_remote_path(&dst_root, &entry.rel_path);
                    let rep = client.remote_to_remote_single_file(
                        &src_node,
                        &remote_src_file,
                        Some(entry.size),
                        entry.mode,
                        &dst_node,
                        &remote_dst_file,
                        chunk_bytes,
                        opts.no_verify,
                        true,
                    )?;
                    files.push(rep);
                }
            } else if src_stat.kind == "file" {
                let dst_stat = client.remote_stat(&dst_node, &dst_raw, false)?;
                let (dst_file, mkdir_parents) =
                    if (dst_stat.exists && dst_stat.kind == "dir") || dst_trailing {
                        let fname = remote_basename(&src_raw).ok_or_else(|| {
                            format!("cannot determine file name of `{src_node}:{src_raw}`")
                        })?;
                        (join_remote_path(&dst_raw, &fname), dst_trailing && !dst_stat.exists)
                    } else {
                        (dst_raw, false)
                    };
                let rep = client.remote_to_remote_single_file(
                    &src_node,
                    &src_raw,
                    Some(src_stat.size),
                    src_stat.mode,
                    &dst_node,
                    &dst_file,
                    chunk_bytes,
                    opts.no_verify,
                    mkdir_parents,
                )?;
                files.push(rep);
            } else {
                return Err(format!(
                    "remote source `{src_node}:{src_raw}` has unsupported type `{}`",
                    src_stat.kind
                ));
            }
            "remote->remote".to_owned()
        }

        (CpEndpoint::Local(src_path), CpEndpoint::Local(dst_path)) => {
            let src_meta = fs::metadata(&src_path).map_err(|e| {
                format!("cannot stat local source `{}`: {e}", src_path.display())
            })?;
            if src_meta.is_dir() {
                if !opts.recursive {
                    return Err(format!(
                        "source `{}` is a directory; pass `-r` / `--recursive` to copy directories",
                        src_path.display()
                    ));
                }
                if dst_path.exists() && !dst_path.is_dir() {
                    return Err(format!(
                        "cannot copy directory `{}` over existing non-directory `{}`",
                        src_path.display(),
                        dst_path.display()
                    ));
                }
                let dst_root = if dst_path.is_dir() && !src_trailing {
                    let base = src_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| {
                            format!("cannot determine directory name of `{}`", src_path.display())
                        })?;
                    dst_path.join(base)
                } else {
                    dst_path
                };
                fs::create_dir_all(&dst_root).map_err(|e| {
                    format!(
                        "failed creating destination directory `{}`: {e}",
                        dst_root.display()
                    )
                })?;

                let mut visited = HashSet::new();
                if let Ok(canon) = fs::canonicalize(&src_path) {
                    visited.insert(canon);
                }
                let mut entries = Vec::new();
                collect_local_recursive(&src_path, &src_path, "", &mut visited, &mut entries)?;

                for entry in entries.iter().filter(|e| e.is_dir) {
                    let rel = validate_safe_rel_path(&entry.rel_path)?;
                    fs::create_dir_all(dst_root.join(rel)).map_err(|e| {
                        format!(
                            "failed creating local subdirectory `{}`: {e}",
                            entry.rel_path
                        )
                    })?;
                }
                for entry in entries.iter().filter(|e| !e.is_dir) {
                    let rel = validate_safe_rel_path(&entry.rel_path)?;
                    let rep = copy_local_single_file(
                        &entry.abs_path,
                        &dst_root.join(rel),
                        chunk_bytes,
                        true,
                    )?;
                    files.push(rep);
                }
            } else {
                let (dst_file, mkdir_parents) = if dst_path.is_dir() || dst_trailing {
                    let fname = src_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| {
                            format!("cannot determine file name of `{}`", src_path.display())
                        })?;
                    (dst_path.join(fname), dst_trailing && !dst_path.exists())
                } else {
                    (dst_path, false)
                };
                let rep = copy_local_single_file(&src_path, &dst_file, chunk_bytes, mkdir_parents)?;
                files.push(rep);
            }
            "local->local".to_owned()
        }
    };

    let elapsed = started.elapsed();
    let elapsed_ms = elapsed.as_millis() as u64;
    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
    let secs = elapsed.as_secs_f64().max(0.001);
    let throughput_mib_s = ((total_bytes as f64 / (1024.0 * 1024.0)) / secs * 100.0).round() / 100.0;
    let single_sha = if files.len() == 1 {
        Some(files[0].sha256.clone())
    } else {
        None
    };

    Ok(CpSummary {
        ok: true,
        direction,
        files_copied: files.len(),
        total_bytes,
        elapsed_ms,
        throughput_mib_s,
        sha256: single_sha,
        files,
    })
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_progress_summary(summary: &CpSummary) -> String {
    let noun = if summary.files_copied == 1 {
        "file"
    } else {
        "files"
    };
    let size_str = format_human_bytes(summary.total_bytes);
    let secs = (summary.elapsed_ms as f64) / 1000.0;
    if let Some(ref sha) = summary.sha256 {
        let short_sha = &sha[..sha.len().min(8)];
        format!(
            "Copied {} {noun} ({size_str}, sha256 {short_sha}…) in {:.2}s ({:.2} MiB/s)",
            summary.files_copied, secs, summary.throughput_mib_s
        )
    } else {
        format!(
            "Copied {} {noun} ({size_str}) in {:.2}s ({:.2} MiB/s)",
            summary.files_copied, secs, summary.throughput_mib_s
        )
    }
}

/// CLI entrypoint for `anix-agent hive cp`.
pub fn run_hive_cp(opts: CpOptions) -> ExitCode {
    let host_sock = opts
        .socket
        .clone()
        .unwrap_or_else(workbench_proto::default_host_socket_path);
    let web_sock = workbench_proto::host_web_socket_path(&host_sock);
    let transport = LocalDaemonTransport::new(web_sock);

    match execute_hive_cp_with_transport(&opts, &transport, DEFAULT_RETRY_BACKOFFS.to_vec()) {
        Ok(summary) => {
            if opts.json {
                match serde_json::to_string_pretty(&summary) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("anix-agent hive cp: failed serializing JSON: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else if !opts.quiet {
                eprintln!("{}", format_progress_summary(&summary));
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if opts.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "error": err,
                    })
                );
            } else {
                eprintln!("anix-agent hive cp: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::{SocketAddr, TcpStream};
    use std::sync::{Arc, Mutex as StdMutex};

    use axum::body::{Body, Bytes};
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{delete, get, post};
    use axum::{Json, Router};
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct TestHiveCli {
        #[command(subcommand)]
        cmd: crate::cli::HiveCommand,
    }

    #[test]
    fn hive_cp_cli_parses_all_flags_and_defaults() {
        let parsed = TestHiveCli::try_parse_from([
            "hive",
            "cp",
            "-r",
            "--chunk-kb",
            "256",
            "--json",
            "-q",
            "--no-verify",
            "--socket",
            "/tmp/host.sock",
            "node-a:/var/data",
            "node-b:/tmp/out",
        ])
        .expect("parse full flags");
        match parsed.cmd {
            crate::cli::HiveCommand::Cp {
                src,
                dst,
                recursive,
                chunk_kb,
                json,
                quiet,
                no_verify,
                socket,
            } => {
                assert_eq!(src, "node-a:/var/data");
                assert_eq!(dst, "node-b:/tmp/out");
                assert!(recursive);
                assert_eq!(chunk_kb, 256);
                assert!(json);
                assert!(quiet);
                assert!(no_verify);
                assert_eq!(socket, Some(PathBuf::from("/tmp/host.sock")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let defaults = TestHiveCli::try_parse_from(["hive", "cp", "./a.bin", "mb3:/tmp/a.bin"])
            .expect("parse defaults");
        match defaults.cmd {
            crate::cli::HiveCommand::Cp {
                recursive,
                chunk_kb,
                json,
                quiet,
                no_verify,
                ..
            } => {
                assert!(!recursive);
                assert_eq!(chunk_kb, 512);
                assert!(!json);
                assert!(!quiet);
                assert!(!no_verify);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_cp_endpoint_handles_unix_macos_windows_drives_dotted_and_ip_nodes() {
        assert_eq!(
            parse_cp_endpoint("/tmp/foo.bin"),
            CpEndpoint::Local(PathBuf::from("/tmp/foo.bin"))
        );
        assert_eq!(
            parse_cp_endpoint("./a:b"),
            CpEndpoint::Local(PathBuf::from("./a:b"))
        );
        assert_eq!(
            parse_cp_endpoint("/tmp/a:b"),
            CpEndpoint::Local(PathBuf::from("/tmp/a:b"))
        );
        assert_eq!(
            parse_cp_endpoint(r"C:\Users\foo\bar.bin"),
            CpEndpoint::Local(PathBuf::from(r"C:\Users\foo\bar.bin"))
        );
        assert_eq!(
            parse_cp_endpoint("D:/bar/baz.txt"),
            CpEndpoint::Local(PathBuf::from("D:/bar/baz.txt"))
        );
        assert_eq!(
            parse_cp_endpoint("E:relative.txt"),
            CpEndpoint::Local(PathBuf::from("E:relative.txt"))
        );
        assert_eq!(
            parse_cp_endpoint("node-a:"),
            CpEndpoint::Local(PathBuf::from("node-a:"))
        );
        assert_eq!(
            parse_cp_endpoint("~/Downloads/app.tar.gz"),
            CpEndpoint::Local(PathBuf::from("~/Downloads/app.tar.gz"))
        );

        assert_eq!(
            parse_cp_endpoint("luthicszhao-mb3:/tmp/x"),
            CpEndpoint::Remote {
                node: "luthicszhao-mb3".to_owned(),
                path: "/tmp/x".to_owned(),
            }
        );
        assert_eq!(
            parse_cp_endpoint("100.64.0.3:/var/log/a.log"),
            CpEndpoint::Remote {
                node: "100.64.0.3".to_owned(),
                path: "/var/log/a.log".to_owned(),
            }
        );
        assert_eq!(
            parse_cp_endpoint("prod.node_1:C:\\Temp\\out.exe"),
            CpEndpoint::Remote {
                node: "prod.node_1".to_owned(),
                path: "C:\\Temp\\out.exe".to_owned(),
            }
        );
    }

    // ---- Real loopback HTTP/1.1 mock cluster serving `/api/nodes/{node}/api/hive/fs/*` ----

    struct MockUpload {
        target: PathBuf,
        part: PathBuf,
        file: Option<File>,
        hasher: Sha256,
        written: u64,
        mode: Option<u32>,
        last_chunk: Option<(u64, usize, String)>,
    }

    #[derive(Default)]
    struct FaultConfig {
        /// Fail chunk upload after writing to simulate network drop mid-response (tests idempotent dedup!).
        fail_post_write_chunk_502: HashMap<u64, usize>,
        /// Fail chunk read with 502 before succeeding.
        fail_read_502: HashMap<u64, usize>,
        /// Return a tampered SHA-256 on `/sha256` to test post-pull verification failure.
        tamper_remote_sha256: bool,
        /// Return a tampered `X-Anix-Chunk-Sha256` on `/read`.
        tamper_read_chunk_sha: bool,
    }

    struct MockClusterState {
        self_node_id: String,
        uploads: StdMutex<HashMap<String, MockUpload>>,
        faults: StdMutex<FaultConfig>,
        remote_hits: StdMutex<usize>,
    }

    #[derive(Deserialize)]
    struct StatQ {
        path: String,
        #[serde(default)]
        recursive: Option<String>,
    }

    #[derive(Deserialize)]
    struct ReadQ {
        path: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        len: Option<usize>,
    }

    #[derive(Deserialize)]
    struct PathQ {
        path: String,
    }

    #[derive(Deserialize)]
    struct MkdirReq {
        path: String,
    }

    #[derive(Deserialize)]
    struct InitReq {
        path: String,
        #[serde(default)]
        mode: Option<u32>,
        #[serde(default)]
        mkdir_parents: bool,
    }

    #[derive(Deserialize)]
    struct ChunkQ {
        id: String,
        #[serde(default)]
        offset: u64,
    }

    #[derive(Deserialize)]
    struct FinishReq {
        id: String,
        expected_sha256: String,
        expected_size: u64,
        #[serde(default)]
        mode: Option<u32>,
    }

    async fn mock_status(State(st): State<Arc<MockClusterState>>) -> Response {
        Json(serde_json::json!({
            "enabled": true,
            "topology": { "node_id": st.self_node_id }
        }))
        .into_response()
    }

    async fn mock_stat(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        Query(q): Query<StatQ>,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        let p = PathBuf::from(&q.path);
        let Ok(meta) = fs::metadata(&p) else {
            return Json(serde_json::json!({
                "ok": true,
                "exists": false,
                "path": p.display().to_string(),
                "kind": "missing",
                "size": 0,
            }))
            .into_response();
        };
        let kind = if meta.is_dir() { "dir" } else { "file" };
        let mut val = serde_json::json!({
            "ok": true,
            "exists": true,
            "path": p.display().to_string(),
            "kind": kind,
            "size": if meta.is_file() { meta.len() } else { 0 },
            "mode": local_unix_mode(&meta),
        });
        if q.recursive.as_deref() == Some("true") && meta.is_dir() {
            let mut visited = HashSet::new();
            let mut raw_entries = Vec::new();
            let _ = collect_local_recursive(&p, &p, "", &mut visited, &mut raw_entries);
            let entries: Vec<serde_json::Value> = raw_entries
                .into_iter()
                .map(|e| {
                    let meta = fs::metadata(&e.abs_path).ok();
                    let sz = if e.is_dir {
                        0
                    } else {
                        meta.as_ref().map(|m| m.len()).unwrap_or(0)
                    };
                    let mode = meta.as_ref().and_then(local_unix_mode);
                    serde_json::json!({
                        "rel_path": e.rel_path,
                        "kind": if e.is_dir { "dir" } else { "file" },
                        "size": sz,
                        "mode": mode,
                    })
                })
                .collect();
            val.as_object_mut()
                .unwrap()
                .insert("entries".to_owned(), serde_json::json!(entries));
        }
        Json(val).into_response()
    }

    async fn mock_read(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        Query(q): Query<ReadQ>,
    ) -> Response {
        use std::io::Seek;
        *st.remote_hits.lock().unwrap() += 1;
        {
            let mut faults = st.faults.lock().unwrap();
            if let Some(rem) = faults.fail_read_502.get_mut(&q.offset)
                && *rem > 0
            {
                *rem -= 1;
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"ok": false, "error": "injected transient 502"})),
                )
                    .into_response();
            }
        }
        let p = PathBuf::from(&q.path);
        let meta = match fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"ok": false, "error": "not found"})),
                )
                    .into_response();
            }
        };
        let total = meta.len();
        let mode = local_unix_mode(&meta);
        let len = q.len.unwrap_or(512 * 1024).clamp(1, 1024 * 1024);
        let mut buf = Vec::new();
        if q.offset < total {
            let mut f = File::open(&p).unwrap();
            f.seek(std::io::SeekFrom::Start(q.offset)).unwrap();
            let want = (total - q.offset).min(len as u64) as usize;
            buf.resize(want, 0);
            let n = read_full_chunk(&mut f, &mut buf).unwrap();
            buf.truncate(n);
        }
        let eof = q.offset + (buf.len() as u64) >= total;
        let mut csha = sha256_hex(&buf);
        if st.faults.lock().unwrap().tamper_read_chunk_sha {
            csha = "0".repeat(64);
        }
        let mut b = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header("X-Anix-File-Size", total.to_string())
            .header("X-Anix-Chunk-Offset", q.offset.to_string())
            .header("X-Anix-Chunk-Len", buf.len().to_string())
            .header("X-Anix-Chunk-Sha256", csha)
            .header("X-Anix-Eof", if eof { "1" } else { "0" });
        if let Some(m) = mode {
            b = b.header(
                "X-Anix-File-Mode",
                HeaderValue::from_str(&format!("{:04o}", m & 0o777)).unwrap(),
            );
        }
        b.body(Body::from(buf)).unwrap()
    }

    async fn mock_sha256(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        Query(q): Query<PathQ>,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        let data = fs::read(&q.path).unwrap();
        let sha = if st.faults.lock().unwrap().tamper_remote_sha256 {
            "f".repeat(64)
        } else {
            sha256_hex(&data)
        };
        Json(serde_json::json!({
            "ok": true,
            "path": q.path,
            "size": data.len() as u64,
            "sha256": sha,
        }))
        .into_response()
    }

    async fn mock_mkdir(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        Json(req): Json<MkdirReq>,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        fs::create_dir_all(&req.path).unwrap();
        Json(serde_json::json!({ "ok": true, "path": req.path })).into_response()
    }

    async fn mock_upload_init(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        Json(req): Json<InitReq>,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        let target = PathBuf::from(&req.path);
        let parent = target.parent().unwrap();
        if req.mkdir_parents {
            fs::create_dir_all(parent).unwrap();
        }
        let id = format!("up_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let part = parent.join(format!(".anix-cp-{id}.part"));
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .unwrap();
        st.uploads.lock().unwrap().insert(
            id.clone(),
            MockUpload {
                target,
                part,
                file: Some(f),
                hasher: Sha256::new(),
                written: 0,
                mode: req.mode,
                last_chunk: None,
            },
        );
        Json(serde_json::json!({
            "ok": true,
            "upload_id": id,
            "target_path": req.path,
            "chunk_max_bytes": 1024 * 1024,
        }))
        .into_response()
    }

    async fn mock_upload_chunk(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        headers: HeaderMap,
        Query(q): Query<ChunkQ>,
        body: Bytes,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        let actual = sha256_hex(&body);
        if let Some(exp) = headers
            .get("x-anix-chunk-sha256")
            .and_then(|v| v.to_str().ok())
            && !actual.eq_ignore_ascii_case(exp)
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"ok": false, "error": "chunk sha mismatch"})),
            )
                .into_response();
        }

        let mut map = st.uploads.lock().unwrap();
        let Some(sess) = map.get_mut(&q.id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"ok": false, "error": "not found"})),
            )
                .into_response();
        };
        if q.offset == sess.written {
            sess.file.as_mut().unwrap().write_all(&body).unwrap();
            sess.hasher.update(&body);
            sess.written += body.len() as u64;
            sess.last_chunk = Some((q.offset, body.len(), actual));

            // Inject post-write 502 if configured to prove client retries idempotently!
            let mut faults = st.faults.lock().unwrap();
            if let Some(rem) = faults.fail_post_write_chunk_502.get_mut(&q.offset)
                && *rem > 0
            {
                *rem -= 1;
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"ok": false, "error": "injected post-write 502"})),
                )
                    .into_response();
            }
            Json(serde_json::json!({"ok": true, "written_bytes": sess.written})).into_response()
        } else if let Some((lo, ll, ref ls)) = sess.last_chunk
            && lo == q.offset
            && ll == body.len()
            && ls.eq_ignore_ascii_case(&actual)
        {
            Json(serde_json::json!({
                "ok": true,
                "written_bytes": sess.written,
                "deduplicated": true
            }))
            .into_response()
        } else {
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"ok": false, "written_bytes": sess.written})),
            )
                .into_response()
        }
    }

    async fn mock_upload_finish(
        State(st): State<Arc<MockClusterState>>,
        AxumPath(_node): AxumPath<String>,
        Json(req): Json<FinishReq>,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        let Some(mut sess) = st.uploads.lock().unwrap().remove(&req.id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"ok": false, "error": "not found"})),
            )
                .into_response();
        };
        if let Some(mut f) = sess.file.take() {
            f.flush().unwrap();
            f.sync_all().unwrap();
        }
        let actual = hex_lower(sess.hasher.finalize().as_slice());
        if sess.written != req.expected_size || !actual.eq_ignore_ascii_case(&req.expected_sha256) {
            let _ = fs::remove_file(&sess.part);
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"ok": false, "error": "finish sha mismatch"})),
            )
                .into_response();
        }
        #[cfg(unix)]
        if let Some(m) = req.mode.or(sess.mode) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&sess.part, fs::Permissions::from_mode(m & 0o777));
        }
        replace_file_atomically(&sess.part, &sess.target).unwrap();
        Json(serde_json::json!({
            "ok": true,
            "path": sess.target.display().to_string(),
            "bytes": sess.written,
            "sha256": actual,
        }))
        .into_response()
    }

    async fn mock_upload_abort(
        State(st): State<Arc<MockClusterState>>,
        AxumPath((_node, id)): AxumPath<(String, String)>,
    ) -> Response {
        *st.remote_hits.lock().unwrap() += 1;
        if let Some(mut sess) = st.uploads.lock().unwrap().remove(&id) {
            sess.file.take();
            let _ = fs::remove_file(&sess.part);
        }
        Json(serde_json::json!({ "ok": true })).into_response()
    }

    struct LoopbackTcpTransport {
        addr: SocketAddr,
    }

    impl CpHttpTransport for LoopbackTcpTransport {
        fn request(
            &self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
            timeout: Duration,
        ) -> Result<LocalHttpBytesResponse, TransportError> {
            let mut stream = TcpStream::connect_timeout(&self.addr, timeout)
                .map_err(|e| TransportError::Connect(e.to_string()))?;
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));

            let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            if let Some(b) = body {
                head.push_str(&format!("Content-Length: {}\r\n", b.len()));
            }
            head.push_str("\r\n");
            stream
                .write_all(head.as_bytes())
                .map_err(|e| TransportError::Io(e.to_string()))?;
            if let Some(b) = body {
                stream
                    .write_all(b)
                    .map_err(|e| TransportError::Io(e.to_string()))?;
            }
            stream
                .flush()
                .map_err(|e| TransportError::Io(e.to_string()))?;

            let mut raw = Vec::new();
            stream
                .read_to_end(&mut raw)
                .map_err(|e| TransportError::Io(e.to_string()))?;
            let sep = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| TransportError::Other("malformed HTTP response".to_owned()))?;
            let head_str = String::from_utf8_lossy(&raw[..sep]);
            let mut lines = head_str.lines();
            let status_line = lines
                .next()
                .ok_or_else(|| TransportError::Other("missing status line".to_owned()))?;
            let status = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| TransportError::Other(format!("bad status line: {status_line}")))?;
            let mut resp_headers = Vec::new();
            let mut chunked = false;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let kt = k.trim();
                    let vt = v.trim();
                    if kt.eq_ignore_ascii_case("transfer-encoding")
                        && vt.to_ascii_lowercase().contains("chunked")
                    {
                        chunked = true;
                    }
                    resp_headers.push((kt.to_owned(), vt.to_owned()));
                }
            }
            let body_slice = &raw[sep + 4..];
            let decoded = if chunked {
                workbench_proto::decode_chunked_bytes(body_slice)
            } else {
                body_slice.to_vec()
            };
            Ok(LocalHttpBytesResponse {
                status,
                headers: resp_headers,
                body: decoded,
            })
        }
    }

    async fn spawn_mock_cluster(
        self_node_id: &str,
        faults: FaultConfig,
    ) -> (SocketAddr, Arc<MockClusterState>, tokio::task::JoinHandle<()>) {
        let state = Arc::new(MockClusterState {
            self_node_id: self_node_id.to_owned(),
            uploads: StdMutex::new(HashMap::new()),
            faults: StdMutex::new(faults),
            remote_hits: StdMutex::new(0),
        });
        let router = Router::new()
            .route("/api/hive/status", get(mock_status))
            .route("/api/nodes/{node}/api/hive/fs/stat", get(mock_stat))
            .route("/api/nodes/{node}/api/hive/fs/read", get(mock_read))
            .route("/api/nodes/{node}/api/hive/fs/sha256", get(mock_sha256))
            .route("/api/nodes/{node}/api/hive/fs/mkdir", post(mock_mkdir))
            .route(
                "/api/nodes/{node}/api/hive/fs/upload/init",
                post(mock_upload_init),
            )
            .route(
                "/api/nodes/{node}/api/hive/fs/upload/chunk",
                post(mock_upload_chunk),
            )
            .route(
                "/api/nodes/{node}/api/hive/fs/upload/finish",
                post(mock_upload_finish),
            )
            .route(
                "/api/nodes/{node}/api/hive/fs/upload/{id}",
                delete(mock_upload_abort),
            )
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (addr, state, handle)
    }

    fn base_opts(src: String, dst: String) -> CpOptions {
        CpOptions {
            src,
            dst,
            recursive: false,
            chunk_kb: 64,
            json: false,
            quiet: true,
            no_verify: false,
            socket: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hive_cp_push_pull_remote_to_remote_local_and_empty_file_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("anix-hive-cp-e2e-{}", Uuid::new_v4()));
        let local_dir = tmp.join("local");
        let node_a_dir = tmp.join("node-a");
        let node_b_dir = tmp.join("node-b");
        for d in [&local_dir, &node_a_dir, &node_b_dir] {
            fs::create_dir_all(d).unwrap();
        }

        let (addr, _state, server) = spawn_mock_cluster("local-mb3", FaultConfig::default()).await;
        let transport = LoopbackTcpTransport { addr };

        // 210 KiB payload -> 4 chunks at 64 KiB each.
        let payload: Vec<u8> = (0..(210 * 1024))
            .map(|i: usize| ((i.wrapping_mul(17) ^ (i >> 5)) & 0xff) as u8)
            .collect();
        let expected_sha = sha256_hex(&payload);
        let src_file = local_dir.join("bundle.bin");
        fs::write(&src_file, &payload).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src_file, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // 1. Local -> Remote (Push into existing directory using scp semantics).
        let push_opts = base_opts(
            src_file.display().to_string(),
            format!("node-a:{}", node_a_dir.display()),
        );
        let push_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&push_opts, &transport, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("push succeeds");
        assert_eq!(push_res.direction, "local->remote");
        assert_eq!(push_res.files_copied, 1);
        assert_eq!(push_res.total_bytes, payload.len() as u64);
        assert_eq!(push_res.sha256.as_deref(), Some(expected_sha.as_str()));
        let on_a = node_a_dir.join("bundle.bin");
        assert_eq!(fs::read(&on_a).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&on_a).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }

        // 2. Remote -> Remote (node-a -> node-b, zero local temp disk).
        let on_b = node_b_dir.join("relayed.bin");
        let r2r_opts = base_opts(
            format!("node-a:{}", on_a.display()),
            format!("node-b:{}", on_b.display()),
        );
        let transport2 = LoopbackTcpTransport { addr };
        let r2r_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&r2r_opts, &transport2, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("remote->remote succeeds");
        assert_eq!(r2r_res.direction, "remote->remote");
        assert_eq!(r2r_res.sha256.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(fs::read(&on_b).unwrap(), payload);

        // 3. Remote -> Local (Pull from node-b).
        let pulled = local_dir.join("pulled.bin");
        let pull_opts = base_opts(
            format!("node-b:{}", on_b.display()),
            pulled.display().to_string(),
        );
        let transport3 = LoopbackTcpTransport { addr };
        let pull_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&pull_opts, &transport3, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("pull succeeds");
        assert_eq!(pull_res.direction, "remote->local");
        assert_eq!(pull_res.sha256.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(fs::read(&pulled).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&pulled).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }

        // 4. Local -> Local atomic streaming copy + 0-byte empty file Push/Pull.
        let local_copy = local_dir.join("local-copy.bin");
        let l2l_opts = base_opts(pulled.display().to_string(), local_copy.display().to_string());
        let transport4 = LoopbackTcpTransport { addr };
        let l2l_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&l2l_opts, &transport4, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("local->local succeeds");
        assert_eq!(l2l_res.direction, "local->local");
        assert_eq!(fs::read(&local_copy).unwrap(), payload);

        let empty_src = local_dir.join("empty.txt");
        fs::write(&empty_src, b"").unwrap();
        let empty_remote = node_a_dir.join("empty.txt");
        let empty_opts = base_opts(
            empty_src.display().to_string(),
            format!("node-a:{}", empty_remote.display()),
        );
        let transport5 = LoopbackTcpTransport { addr };
        let empty_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&empty_opts, &transport5, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("0-byte push succeeds");
        assert_eq!(empty_res.total_bytes, 0);
        assert_eq!(empty_res.sha256.as_deref(), Some(EMPTY_SHA256_HEX));
        assert_eq!(fs::metadata(&empty_remote).unwrap().len(), 0);

        server.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hive_cp_recursive_directory_and_self_node_optimization() {
        let tmp = std::env::temp_dir().join(format!("anix-hive-cp-rec-{}", Uuid::new_v4()));
        let src_tree = tmp.join("src_tree");
        fs::create_dir_all(src_tree.join("nested/deep")).unwrap();
        fs::create_dir_all(src_tree.join("empty_dir")).unwrap();
        fs::write(src_tree.join("top.txt"), b"top-data").unwrap();
        fs::write(src_tree.join("nested/deep/leaf.bin"), vec![42u8; 90_000]).unwrap();

        let (addr, state, server) = spawn_mock_cluster("local-mb3", FaultConfig::default()).await;

        // Without -r, copying a directory must fail cleanly instructing to pass `-r`.
        let no_rec = base_opts(
            src_tree.display().to_string(),
            format!("node-a:{}", tmp.join("dst_fail").display()),
        );
        let transport0 = LoopbackTcpTransport { addr };
        let err = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&no_rec, &transport0, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(err.contains("-r"), "expected -r hint, got: {err}");

        // Push directory recursively Local -> Remote.
        let remote_dir = tmp.join("remote_tree");
        let mut rec_push = base_opts(
            src_tree.display().to_string(),
            format!("node-a:{}", remote_dir.display()),
        );
        rec_push.recursive = true;
        let transport1 = LoopbackTcpTransport { addr };
        let res1 = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&rec_push, &transport1, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("recursive push succeeds");
        assert_eq!(res1.files_copied, 2);
        assert!(remote_dir.join("empty_dir").is_dir());
        assert_eq!(fs::read(remote_dir.join("top.txt")).unwrap(), b"top-data");
        assert_eq!(
            fs::read(remote_dir.join("nested/deep/leaf.bin")).unwrap(),
            vec![42u8; 90_000]
        );

        // Relay directory recursively Remote -> Remote (node-a -> node-b).
        let remote_b_dir = tmp.join("remote_b_tree");
        let mut rec_r2r = base_opts(
            format!("node-a:{}", remote_dir.display()),
            format!("node-b:{}", remote_b_dir.display()),
        );
        rec_r2r.recursive = true;
        let transport_r2r = LoopbackTcpTransport { addr };
        let res_r2r = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&rec_r2r, &transport_r2r, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("recursive remote->remote succeeds");
        assert_eq!(res_r2r.direction, "remote->remote");
        assert_eq!(res_r2r.files_copied, 2);
        assert!(remote_b_dir.join("empty_dir").is_dir());
        assert_eq!(
            fs::read(remote_b_dir.join("nested/deep/leaf.bin")).unwrap(),
            vec![42u8; 90_000]
        );

        // Pull directory recursively Remote -> Local.
        let pulled_dir = tmp.join("pulled_tree");
        let mut rec_pull = base_opts(
            format!("node-b:{}", remote_b_dir.display()),
            pulled_dir.display().to_string(),
        );
        rec_pull.recursive = true;
        let transport2 = LoopbackTcpTransport { addr };
        let res2 = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&rec_pull, &transport2, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("recursive pull succeeds");
        assert_eq!(res2.files_copied, 2);
        assert!(pulled_dir.join("empty_dir").is_dir());
        assert_eq!(
            fs::read(pulled_dir.join("nested/deep/leaf.bin")).unwrap(),
            vec![42u8; 90_000]
        );

        // Self-node optimization: `local-mb3:<path>` resolves as local with ZERO remote proxy hits.
        *state.remote_hits.lock().unwrap() = 0;
        let self_dst = tmp.join("self_copy.txt");
        let self_opts = base_opts(
            format!("local-mb3:{}", src_tree.join("top.txt").display()),
            format!("local-mb3:{}", self_dst.display()),
        );
        let transport3 = LoopbackTcpTransport { addr };
        let res3 = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&self_opts, &transport3, vec![Duration::from_millis(5)])
        })
        .await
        .unwrap()
        .expect("self-node copy succeeds");
        assert_eq!(res3.direction, "local->local");
        assert_eq!(*state.remote_hits.lock().unwrap(), 0);
        assert_eq!(fs::read(&self_dst).unwrap(), b"top-data");

        server.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hive_cp_retries_transient_502_and_cleans_part_on_tampered_sha256() {
        let tmp = std::env::temp_dir().join(format!("anix-hive-cp-faults-{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();

        let payload: Vec<u8> = (0..(160 * 1024))
            .map(|i: usize| ((i.wrapping_mul(13) + 7) & 0xff) as u8)
            .collect();
        let src_file = tmp.join("src.bin");
        fs::write(&src_file, &payload).unwrap();

        // 1. Inject 2 post-write 502s on chunk offset 65536 (Push) and 2 read 502s on offset 65536 (Pull).
        let mut faults = FaultConfig::default();
        faults.fail_post_write_chunk_502.insert(65536, 2);
        faults.fail_read_502.insert(65536, 2);
        let (addr, state, server) = spawn_mock_cluster("local-mb3", faults).await;

        let pushed = tmp.join("pushed.bin");
        let push_opts = base_opts(
            src_file.display().to_string(),
            format!("node-a:{}", pushed.display()),
        );
        let transport1 = LoopbackTcpTransport { addr };
        let backoffs = vec![
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(5),
        ];
        let b1 = backoffs.clone();
        let push_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&push_opts, &transport1, b1)
        })
        .await
        .unwrap()
        .expect("push must recover from two 502s via idempotent chunk retry");
        assert_eq!(push_res.total_bytes, payload.len() as u64);
        assert_eq!(fs::read(&pushed).unwrap(), payload);

        let pulled = tmp.join("pulled.bin");
        let pull_opts = base_opts(
            format!("node-a:{}", pushed.display()),
            pulled.display().to_string(),
        );
        let transport2 = LoopbackTcpTransport { addr };
        let b2 = backoffs.clone();
        let pull_res = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&pull_opts, &transport2, b2)
        })
        .await
        .unwrap()
        .expect("pull must recover from two 502s");
        assert_eq!(pull_res.total_bytes, payload.len() as u64);
        assert_eq!(fs::read(&pulled).unwrap(), payload);

        // 2. Tampered remote `/sha256` on Pull -> must fail, keep existing target untouched, and remove `.part`!
        let existing_dst = tmp.join("precious.bin");
        fs::write(&existing_dst, b"keep-me-intact").unwrap();
        state.faults.lock().unwrap().tamper_remote_sha256 = true;
        let bad_pull = base_opts(
            format!("node-a:{}", pushed.display()),
            existing_dst.display().to_string(),
        );
        let transport3 = LoopbackTcpTransport { addr };
        let b3 = backoffs.clone();
        let err = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&bad_pull, &transport3, b3)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            err.contains("SHA-256"),
            "expected SHA-256 mismatch error, got: {err}"
        );
        assert_eq!(
            fs::read(&existing_dst).unwrap(),
            b"keep-me-intact",
            "existing destination file must not be overwritten on SHA-256 mismatch"
        );
        let leftover_parts: Vec<PathBuf> = fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".part"))
            })
            .collect();
        assert!(
            leftover_parts.is_empty(),
            "failed pull must leave zero .part files behind: {leftover_parts:?}"
        );

        // 3. Per-chunk SHA-256 tamper must fail even with `--no-verify` and abort remote `.part` on Remote->Remote!
        {
            let mut f = state.faults.lock().unwrap();
            f.tamper_remote_sha256 = false;
            f.tamper_read_chunk_sha = true;
        }
        let r2r_tampered_dst = tmp.join("r2r_should_not_exist.bin");
        let mut bad_r2r = base_opts(
            format!("node-a:{}", pushed.display()),
            format!("node-b:{}", r2r_tampered_dst.display()),
        );
        bad_r2r.no_verify = true;
        let transport4 = LoopbackTcpTransport { addr };
        let err_r2r = tokio::task::spawn_blocking(move || {
            execute_hive_cp_with_transport(&bad_r2r, &transport4, backoffs)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            err_r2r.contains("chunk sha256 mismatch"),
            "expected per-chunk sha256 error, got: {err_r2r}"
        );
        assert!(!r2r_tampered_dst.exists());
        let leftover_parts_after_r2r: Vec<PathBuf> = fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".part"))
            })
            .collect();
        assert!(
            leftover_parts_after_r2r.is_empty(),
            "aborted remote->remote must clean remote .part via DELETE /upload/{{id}}: {leftover_parts_after_r2r:?}"
        );

        server.abort();
        let _ = fs::remove_dir_all(&tmp);
    }
}
