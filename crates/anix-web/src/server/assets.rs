//! Embedded WebUI static asset serving and HTTP/WebSocket gzip compression helpers.

use std::io::Write as _;
use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::ws::Message;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use super::AppState;

mod web_assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

const HTTP_GZIP_MIN_BYTES: usize = 1024;
const HTTP_GZIP_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(super) const WS_GZIP_MIN_BYTES: usize = 4096;

pub(super) fn gunzip_bytes(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut dec = GzDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).ok()?;
    Some(out)
}

fn read_embedded_asset_raw(path: &str) -> Option<Vec<u8>> {
    let asset = web_assets::get_embedded_asset(path)?;
    if asset.gzipped {
        gunzip_bytes(asset.bytes)
    } else {
        Some(asset.bytes.to_vec())
    }
}

pub(crate) fn request_accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ae| {
            ae.split(',').any(|part| {
                let mut segs = part.split(';');
                let enc = segs.next().unwrap_or("").trim();
                if !enc.eq_ignore_ascii_case("gzip") {
                    return false;
                }
                for param in segs {
                    if let Some((k, v)) = param.split_once('=')
                        && k.trim().eq_ignore_ascii_case("q")
                        && v.trim().parse::<f32>().ok() == Some(0.0)
                    {
                        return false;
                    }
                }
                true
            })
        })
}

fn gzip_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 3), Compression::fast());
    enc.write_all(raw).ok()?;
    let gz = enc.finish().ok()?;
    (gz.len() + 32 < raw.len()).then_some(gz)
}

pub(crate) fn encode_ws_outgoing(text: String, compress: bool) -> Message {
    if compress
        && text.len() >= WS_GZIP_MIN_BYTES
        && let Some(gz) = gzip_bytes(text.as_bytes())
    {
        return Message::Binary(gz.into());
    }
    Message::Text(text.into())
}

pub(super) fn is_compressible_content_type(ct: &str) -> bool {
    let mime = ct.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return true;
    }
    if mime.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    mime.starts_with("text/")
        || mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("application/xml")
        || mime.eq_ignore_ascii_case("image/svg+xml")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

pub(crate) async fn gzip_response_middleware(req: Request, next: Next) -> Response {
    let accepts_gzip = request_accepts_gzip(req.headers());
    let is_upgrade = req.headers().contains_key(header::UPGRADE);
    let resp = next.run(req).await;
    if !accepts_gzip || is_upgrade {
        return resp;
    }
    let status = resp.status();
    if status == StatusCode::SWITCHING_PROTOCOLS
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status.is_informational()
    {
        return resp;
    }
    if resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    if let Some(ct) = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        && !is_compressible_content_type(ct)
    {
        return resp;
    }
    if let Some(cl) = resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && !(HTTP_GZIP_MIN_BYTES..=HTTP_GZIP_MAX_BYTES).contains(&cl)
    {
        return resp;
    }

    let (mut parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, HTTP_GZIP_MAX_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if bytes.len() < HTTP_GZIP_MIN_BYTES {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Some(gz) = gzip_bytes(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Ok(len_val) = HeaderValue::from_str(&gz.len().to_string()) {
        parts.headers.insert(header::CONTENT_LENGTH, len_val);
    } else {
        parts.headers.remove(header::CONTENT_LENGTH);
    }
    Response::from_parts(parts, Body::from(gz))
}

pub(crate) fn embedded_ui_build_id() -> &'static str {
    static BUILD_ID: OnceLock<String> = OnceLock::new();
    BUILD_ID.get_or_init(|| {
        use sha2::{Digest, Sha256};
        if let Some(raw) = read_embedded_asset_raw("index.html") {
            if let Ok(html) = std::str::from_utf8(&raw)
                && let Some(start) = html.find("/assets/index-")
            {
                let rest = &html[start + "/assets/".len()..];
                if let Some(end) = rest.find(".js") {
                    let asset = &rest[..end + 3];
                    if asset.len() <= 48 && !asset.contains('"') && !asset.contains(' ') {
                        return asset.to_owned();
                    }
                }
            }
            let hash = Sha256::digest(&raw);
            let mut hex = String::with_capacity(12);
            for b in &hash[..6] {
                hex.push_str(&format!("{b:02x}"));
            }
            hex
        } else {
            "dev".to_owned()
        }
    })
}

fn serve_embedded_file(path: &str, immutable: bool, headers: &HeaderMap) -> Option<Response> {
    let asset = web_assets::get_embedded_asset(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let (body, serve_gzip) = if asset.gzipped {
        if request_accepts_gzip(headers) {
            (Body::from(asset.bytes), true)
        } else {
            (Body::from(gunzip_bytes(asset.bytes)?), false)
        }
    } else {
        (Body::from(asset.bytes), false)
    };

    let mut resp = Response::new(body);
    let hdrs = resp.headers_mut();
    if immutable {
        if let Ok(ct) = HeaderValue::from_str(mime.as_ref()) {
            hdrs.insert(header::CONTENT_TYPE, ct);
        }
        hdrs.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    } else {
        if let Ok(ct) = HeaderValue::from_str(&format!("{}; charset=utf-8", mime.as_ref())) {
            hdrs.insert(header::CONTENT_TYPE, ct);
        }
        hdrs.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
        );
        hdrs.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        hdrs.insert(header::EXPIRES, HeaderValue::from_static("0"));
        if let Ok(build_val) = HeaderValue::from_str(embedded_ui_build_id()) {
            hdrs.insert(HeaderName::from_static("x-anix-ui-build"), build_val);
        }
    }
    if asset.gzipped {
        hdrs.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        if serve_gzip {
            hdrs.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
    }
    Some(resp)
}

pub(crate) fn serve_ui_index(
    dev_ui_dir: Option<&std::path::Path>,
    headers: &HeaderMap,
) -> Response {
    if let Some(dir) = dev_ui_dir
        && let Ok(bytes) = std::fs::read(dir.join("index.html"))
    {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (
                    header::CACHE_CONTROL,
                    "no-store, no-cache, must-revalidate, max-age=0",
                ),
                (header::PRAGMA, "no-cache"),
                (header::EXPIRES, "0"),
            ],
            bytes,
        )
            .into_response();
    }
    serve_embedded_file("index.html", false, headers)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "missing web/dist/index.html").into_response())
}

pub(crate) fn serve_ui_asset(
    dev_ui_dir: Option<&std::path::Path>,
    path: &str,
    headers: &HeaderMap,
) -> Response {
    if path.contains("..") {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let rel = format!("assets/{path}");
    if let Some(dir) = dev_ui_dir
        && let Ok(bytes) = std::fs::read(dir.join(&rel))
    {
        let mime = mime_guess::from_path(&rel).first_or_octet_stream();
        return ([(header::CONTENT_TYPE, mime.as_ref().to_owned())], bytes).into_response();
    }
    serve_embedded_file(&rel, true, headers)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "asset not found").into_response())
}

pub(super) async fn serve_index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    serve_ui_index(state.dev_ui_dir.as_deref(), &headers)
}

pub(super) async fn serve_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    serve_ui_asset(state.dev_ui_dir.as_deref(), &path, &headers)
}

pub(super) async fn serve_spa_fallback(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    serve_index(State(state), headers).await
}
