//! Pure-stdlib local daemon IPC helpers (Unix domain sockets on Unix, authenticated loopback
//! descriptor TCP on Windows) shared across `workbench-client`, `anix-web`, `anix-hive`, and
//! `anix-acp`.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::paths::xdg_state_root;

/// Platform-native local IPC stream (`UnixStream` on Unix, authenticated `TcpStream` on Windows).
#[cfg(unix)]
pub type LocalStream = std::os::unix::net::UnixStream;
/// Platform-native local IPC stream (`UnixStream` on Unix, authenticated `TcpStream` on Windows).
#[cfg(not(unix))]
pub type LocalStream = std::net::TcpStream;

/// Environment variable overriding the default host daemon socket path.
pub const ENV_HOST_SOCKET: &str = "ANIX_AGENT_SOCKET";

/// Structured error returned by [`local_http_ipc_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalIpcError {
    /// Failed to locate or connect to the local daemon socket / loopback descriptor.
    Connect(String),
    /// Failed while writing the request or reading the response over the socket.
    Io(String),
    /// The daemon returned a malformed HTTP/1.1 framing response.
    Protocol(String),
}

impl LocalIpcError {
    /// Returns `true` when the local daemon socket itself could not be reached.
    pub fn is_connect(&self) -> bool {
        matches!(self, Self::Connect(_))
    }
}

impl fmt::Display for LocalIpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(msg) | Self::Io(msg) | Self::Protocol(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LocalIpcError {}

/// Resolve the default local `anix-agent daemon` control socket path (`ANIX_AGENT_SOCKET` >
/// `$XDG_STATE_HOME/anix-agent/host.sock` > `~/.local/state/anix-agent/host.sock`).
pub fn default_host_socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os(ENV_HOST_SOCKET).filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let state_root = xdg_state_root().unwrap_or_else(std::env::temp_dir);
    state_root.join("anix-agent").join("host.sock")
}

/// Companion internal HTTP/WS Unix socket (or Windows loopback descriptor) beside `host_sock`.
pub fn host_web_socket_path(host_sock: &Path) -> PathBuf {
    if host_sock.extension().and_then(|s| s.to_str()) == Some("sock") {
        host_sock.with_extension("web.sock")
    } else {
        let mut s = host_sock.as_os_str().to_os_string();
        s.push(".web.sock");
        PathBuf::from(s)
    }
}

/// Parse a Windows loopback descriptor file (`"<ip>:<port> <token>"`).
pub fn read_loopback_descriptor(path: &Path) -> io::Result<(String, String)> {
    let raw = std::fs::read_to_string(path)?;
    let mut parts = raw.split_whitespace();
    let addr = parts.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing address in loopback descriptor",
        )
    })?;
    let token = parts.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing token in loopback descriptor",
        )
    })?;
    Ok((addr.to_owned(), token.to_owned()))
}

/// Connect to a local line-oriented IPC server (Unix domain socket on Unix, or Windows loopback
/// descriptor followed by an `AUTH <token>\n` handshake line).
pub fn connect_authenticated_local_stream(path: &Path) -> io::Result<LocalStream> {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(path)
    }
    #[cfg(not(unix))]
    {
        let (addr, token) = read_loopback_descriptor(path)?;
        let mut stream = std::net::TcpStream::connect(&addr)?;
        let _ = stream.set_nodelay(true);
        writeln!(stream, "AUTH {token}")?;
        stream.flush()?;
        Ok(stream)
    }
}

/// Read strictly up to `\n` one byte at a time (max 256 bytes, never over-reading pipelined
/// frames) and verify an `AUTH <expected_token>` loopback handshake line.
pub fn verify_loopback_auth_line<R: Read>(reader: &mut R, expected_token: &str) -> bool {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while line.len() < 256 {
        match reader.read(&mut byte) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
        }
    }
    let Ok(text) = std::str::from_utf8(&line) else {
        return false;
    };
    text.trim().strip_prefix("AUTH ") == Some(expected_token)
}

/// Replace any existing `key=...` query parameter with `key=value` (or leave unchanged when
/// `value` is `None` / empty).
pub fn replace_query_param(path_and_query: &str, key: &str, value: Option<&str>) -> String {
    let Some(val) = value.filter(|v| !v.is_empty()) else {
        return path_and_query.to_owned();
    };
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let prefix = format!("{key}=");
    let mut kept: Vec<&str> = query
        .map(|q| {
            q.split('&')
                .filter(|pair| !pair.is_empty() && !pair.starts_with(&prefix))
                .collect()
        })
        .unwrap_or_default();
    let new_pair = format!("{key}={val}");
    kept.push(&new_pair);
    format!("{path}?{}", kept.join("&"))
}

/// Append a `key=value` query parameter to a path-and-query string unless already present.
pub fn append_query_param(path_and_query: &str, key: &str, value: &str) -> String {
    if value.is_empty() {
        return path_and_query.to_owned();
    }
    let marker = format!("{key}=");
    if let Some((_, q)) = path_and_query.split_once('?')
        && q.split('&').any(|part| part.starts_with(&marker))
    {
        return path_and_query.to_owned();
    }
    if path_and_query.contains('?') {
        format!("{path_and_query}&{key}={value}")
    } else {
        format!("{path_and_query}?{key}={value}")
    }
}

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body directly on bytes so multi-byte UTF-8
/// sequences split across chunk boundaries decode losslessly.
pub fn decode_chunked_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(crlf) = rest.windows(2).position(|w| w == b"\r\n") {
        let size_line = std::str::from_utf8(&rest[..crlf]).unwrap_or("");
        let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        let after = &rest[crlf + 2..];
        if n == 0 || after.len() < n {
            break;
        }
        out.extend_from_slice(&after[..n]);
        let rem = &after[n..];
        rest = rem.strip_prefix(b"\r\n").unwrap_or(rem);
    }
    out
}

/// Decode a UTF-8 HTTP/1.1 `Transfer-Encoding: chunked` body into a `String`.
pub fn decode_chunked_body(raw: &str) -> String {
    String::from_utf8_lossy(&decode_chunked_bytes(raw.as_bytes())).into_owned()
}

/// Raw binary HTTP/1.1 response returned by [`local_http_ipc_bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHttpBytesResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl LocalHttpBytesResponse {
    /// Case-insensitive lookup returning the first matching response header value.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Send a single synchronous HTTP/1.1 (`Connection: close`) request over any `Read + Write`
/// stream, returning status code, parsed headers, and decoded raw body bytes.
pub fn send_http1_close_request_full<S: Read + Write>(
    stream: &mut S,
    method: &str,
    host_header: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<LocalHttpBytesResponse, LocalIpcError> {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n");
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    let body_bytes = body.unwrap_or(&[]);
    if body.is_some() {
        head.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    head.push_str("Connection: close\r\n\r\n");

    let mut frame = Vec::with_capacity(head.len() + body_bytes.len());
    frame.extend_from_slice(head.as_bytes());
    frame.extend_from_slice(body_bytes);
    stream
        .write_all(&frame)
        .and_then(|()| stream.flush())
        .map_err(|e| LocalIpcError::Io(format!("HTTP write failed: {e}")))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| LocalIpcError::Io(format!("HTTP read failed: {e}")))?;
    let Some(split_pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(LocalIpcError::Protocol(
            "malformed HTTP response".to_owned(),
        ));
    };
    let resp_head = String::from_utf8_lossy(&raw[..split_pos]);
    let mut lines = resp_head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| LocalIpcError::Protocol("missing HTTP status".to_owned()))?;
    let mut headers = Vec::new();
    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_owned();
            let val = v.trim().to_owned();
            if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if key.eq_ignore_ascii_case("content-length")
                && let Ok(n) = val.parse::<usize>()
            {
                content_length = Some(n);
            }
            headers.push((key, val));
        }
    }
    let resp_body = &raw[split_pos + 4..];
    let decoded = if is_chunked {
        decode_chunked_bytes(resp_body)
    } else if let Some(cl) = content_length
        && resp_body.len() >= cl
    {
        resp_body[..cl].to_vec()
    } else {
        resp_body.to_vec()
    };
    Ok(LocalHttpBytesResponse {
        status,
        headers,
        body: decoded,
    })
}

/// Send a single synchronous HTTP/1.1 (`Connection: close`) request over any `Read + Write`
/// stream, parse the status code, and transparently decode `Transfer-Encoding: chunked` bodies.
pub fn send_http1_close_request<S: Read + Write>(
    stream: &mut S,
    method: &str,
    host_header: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), LocalIpcError> {
    let resp =
        send_http1_close_request_full(stream, method, host_header, path, extra_headers, body)?;
    Ok((resp.status, resp.body))
}

/// Perform a single synchronous raw-bytes HTTP/1.1 request over the daemon's internal
/// `host.web.sock` (Unix domain socket on Unix; Bearer-authenticated loopback TCP on Windows).
pub fn local_http_ipc_bytes(
    web_sock: &Path,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<LocalHttpBytesResponse, LocalIpcError> {
    #[cfg(unix)]
    let (mut stream, bearer): (std::os::unix::net::UnixStream, Option<String>) = {
        let s = std::os::unix::net::UnixStream::connect(web_sock).map_err(|e| {
            LocalIpcError::Connect(format!(
                "cannot connect to local daemon `{}` ({e})",
                web_sock.display()
            ))
        })?;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        (s, None)
    };
    #[cfg(not(unix))]
    let (mut stream, bearer): (std::net::TcpStream, Option<String>) = {
        let (addr, tok) = read_loopback_descriptor(web_sock).map_err(|e| {
            LocalIpcError::Connect(format!(
                "cannot read local daemon descriptor `{}` ({e})",
                web_sock.display()
            ))
        })?;
        let s = std::net::TcpStream::connect(&addr).map_err(|e| {
            LocalIpcError::Connect(format!("cannot connect to local daemon `{addr}` ({e})"))
        })?;
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        (s, Some(format!("Bearer {tok}")))
    };

    let mut hdrs: Vec<(&str, &str)> = headers.to_vec();
    let has_auth = hdrs
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
    if !has_auth && let Some(ref auth) = bearer {
        hdrs.push(("Authorization", auth.as_str()));
    }
    send_http1_close_request_full(&mut stream, method, "localhost", path, &hdrs, body)
}

/// Perform a single synchronous HTTP/1.1 JSON request over the daemon's internal `host.web.sock`
/// (Unix domain socket on Unix; Bearer-authenticated loopback TCP descriptor on Windows).
pub fn local_http_ipc_json(
    web_sock: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), LocalIpcError> {
    let resp = local_http_ipc_bytes(
        web_sock,
        method,
        path,
        &[("Content-Type", "application/json")],
        Some(body.unwrap_or("").as_bytes()),
        timeout,
    )?;
    Ok((resp.status, String::from_utf8_lossy(&resp.body).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_chunked_handles_extensions_and_split_utf8() {
        assert_eq!(
            decode_chunked_body("5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"),
            "hello world"
        );

        // Split the 3-byte UTF-8 sequence for '你' (E4 BD A0) across two HTTP chunks.
        let mut wire = Vec::new();
        wire.extend_from_slice(b"2\r\n");
        wire.extend_from_slice(&[0xE4, 0xBD]);
        wire.extend_from_slice(b"\r\n4\r\n");
        wire.extend_from_slice(&[0xA0, 0xE5, 0xA5, 0xBD]);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        let decoded = String::from_utf8(decode_chunked_bytes(&wire)).expect("valid utf-8");
        assert_eq!(decoded, "你好");
    }

    #[test]
    fn host_web_socket_path_handles_sock_and_custom_extensions() {
        assert_eq!(
            host_web_socket_path(Path::new("/tmp/host.sock")),
            PathBuf::from("/tmp/host.web.sock")
        );
        assert_eq!(
            host_web_socket_path(Path::new("/tmp/custom")),
            PathBuf::from("/tmp/custom.web.sock")
        );
    }

    #[test]
    fn read_loopback_descriptor_validates_fields() {
        let dir = std::env::temp_dir().join(format!("ax-desc-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ok_path = dir.join("ok.sock");
        std::fs::write(&ok_path, "127.0.0.1:41234 secret-token\n").unwrap();
        assert_eq!(
            read_loopback_descriptor(&ok_path).unwrap(),
            ("127.0.0.1:41234".to_owned(), "secret-token".to_owned())
        );

        let bad_path = dir.join("bad.sock");
        std::fs::write(&bad_path, "127.0.0.1:41234\n").unwrap();
        assert!(read_loopback_descriptor(&bad_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_loopback_auth_line_does_not_overread_pipelined_frames() {
        let mut cursor = io::Cursor::new(b"AUTH secret-123\r\n{\"jsonrpc\":\"2.0\"}\n".to_vec());
        assert!(verify_loopback_auth_line(&mut cursor, "secret-123"));
        let mut rest = String::new();
        cursor.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "{\"jsonrpc\":\"2.0\"}\n");

        let mut wrong = io::Cursor::new(b"AUTH nope\n".to_vec());
        assert!(!verify_loopback_auth_line(&mut wrong, "secret-123"));

        let mut eof = io::Cursor::new(Vec::<u8>::new());
        assert!(!verify_loopback_auth_line(&mut eof, "secret-123"));
    }

    #[test]
    fn append_query_param_avoids_duplicates() {
        assert_eq!(append_query_param("/ws", "token", "abc"), "/ws?token=abc");
        assert_eq!(
            append_query_param("/ws?a=1", "token", "abc"),
            "/ws?a=1&token=abc"
        );
        assert_eq!(
            append_query_param("/ws?token=existing&a=1", "token", "abc"),
            "/ws?token=existing&a=1"
        );
        assert_eq!(append_query_param("/ws", "token", ""), "/ws");
        assert_eq!(
            replace_query_param("/ws?token=old&a=1", "token", Some("new")),
            "/ws?a=1&token=new"
        );
        assert_eq!(replace_query_param("/ws?a=1", "token", None), "/ws?a=1");
    }

    #[test]
    fn decode_chunked_handles_malformed_and_truncated_gracefully() {
        assert_eq!(decode_chunked_body("zzzz\r\nhello\r\n"), "");
        assert_eq!(decode_chunked_body("10\r\nshort"), "");
        assert_eq!(decode_chunked_body("0\r\n\r\n"), "");
    }

    #[test]
    fn send_http1_close_request_full_parses_headers_and_binary_body() {
        struct MockStream {
            written: Vec<u8>,
            response: io::Cursor<Vec<u8>>,
        }
        impl Read for MockStream {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.response.read(buf)
            }
        }
        impl Write for MockStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.written.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bin_payload: Vec<u8> = (0u8..=255).collect();
        let mut resp_wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Anix-File-Size: 256\r\nX-Anix-Eof: 1\r\nContent-Length: {}\r\n\r\n",
            bin_payload.len()
        )
        .into_bytes();
        resp_wire.extend_from_slice(&bin_payload);

        let mut mock = MockStream {
            written: Vec::new(),
            response: io::Cursor::new(resp_wire),
        };
        let resp = send_http1_close_request_full(
            &mut mock,
            "GET",
            "localhost",
            "/api/hive/fs/read?path=%2Ftmp%2Fa",
            &[("X-Anix-Chunk-Sha256", "abc")],
            None,
        )
        .expect("parse binary response");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("x-anix-file-size"), Some("256"));
        assert_eq!(resp.header("X-ANIX-EOF"), Some("1"));
        assert_eq!(resp.body, bin_payload);

        // Chunked binary payload.
        let mut chunked_wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Test: ok\r\n\r\n3\r\n\x00\xff\x7f\r\n0\r\n\r\n".to_vec();
        let mut mock2 = MockStream {
            written: Vec::new(),
            response: io::Cursor::new(std::mem::take(&mut chunked_wire)),
        };
        let resp2 = send_http1_close_request_full(
            &mut mock2,
            "POST",
            "localhost",
            "/api/hive/fs/upload/chunk?id=u1&offset=0",
            &[("Content-Type", "application/octet-stream")],
            Some(&[1, 2, 3]),
        )
        .expect("parse chunked response");
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.header("x-test"), Some("ok"));
        assert_eq!(resp2.body, vec![0x00, 0xff, 0x7f]);
    }
}
