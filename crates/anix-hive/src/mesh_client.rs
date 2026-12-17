//! Outbound HTTP/1.1 & `APQT/1` client helpers for Hive mesh peering, gossip, enrollment,
//! and governance pushes.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use hive_auth::{
    EnrollRequest, PqClientPool, PqServerConfig, SignedCrl, SignedPolicy, SignedTrustRing,
};
use hive_router::MaildirEnvelope;
use serde::Serialize;

use crate::mesh_http::PeerAnnouncement;

/// Extract `host:port` from `anixh://host:port[/...]`, `http://host[:port][/...]`,
/// `https://host[:port][/...]`, or bare `host:port`.
///
/// `http://` and `https://` default to ports `80` and `443` respectively when omitted
/// (e.g. `http://anix.agent.1e8d.com` -> `anix.agent.1e8d.com:80`).
pub fn parse_mesh_host_port(endpoint: &str) -> Result<String, String> {
    let trimmed = endpoint.trim();
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("anixh://") {
        (None, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (Some(80u16), r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (Some(443u16), r)
    } else {
        (None, trimmed)
    };
    let authority = rest.split('/').next().unwrap_or("").trim();
    if authority.is_empty() {
        return Err(format!(
            "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
        ));
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6_host, suffix)) = after_bracket.split_once(']') else {
            return Err(format!(
                "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
            ));
        };
        if ipv6_host.is_empty() {
            return Err(format!(
                "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
            ));
        }
        if let Some(port_str) = suffix.strip_prefix(':') {
            if port_str.parse::<u16>().is_ok() {
                return Ok(authority.to_string());
            }
        } else if suffix.is_empty()
            && let Some(port) = default_port
        {
            return Ok(format!("[{ipv6_host}]:{port}"));
        }
        return Err(format!(
            "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
        ));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if !host.is_empty() && port.parse::<u16>().is_ok() {
            return Ok(authority.to_string());
        }
        return Err(format!(
            "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
        ));
    }
    if let Some(port) = default_port {
        return Ok(format!("{authority}:{port}"));
    }
    Err(format!(
        "invalid hive mesh address `{endpoint}` (expected `anixh://host:port`)"
    ))
}

/// Send an HTTP/1.1 `POST` with JSON payload to a remote Hive gateway.
pub fn post_json(
    endpoint: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
    timeout_ms: u64,
) -> Result<(u16, Vec<u8>), String> {
    let host_port = parse_mesh_host_port(endpoint)?;
    let timeout = Duration::from_millis(timeout_ms.clamp(500, 30_000));
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("failed resolving `{host_port}`: {e}"))?
        .next()
        .ok_or_else(|| format!("no socket address resolved for `{host_port}`"))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("failed connecting to `{host_port}`: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let host_header = host_port.strip_suffix(":80").unwrap_or(&host_port);
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("X-Hive-Token: {tok}\r\n"));
    }
    req.push_str("\r\n");

    let mut frame = Vec::with_capacity(req.len() + body.len());
    frame.extend_from_slice(req.as_bytes());
    frame.extend_from_slice(body);

    stream
        .write_all(&frame)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed sending HTTP request to `{host_port}{path}`: {e}"))?;

    let mut raw_resp = Vec::new();
    stream
        .read_to_end(&mut raw_resp)
        .map_err(|e| format!("failed reading HTTP response from `{host_port}{path}`: {e}"))?;

    let split_pos = raw_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("malformed HTTP response from `{host_port}{path}`"))?;
    let head = String::from_utf8_lossy(&raw_resp[..split_pos]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("missing HTTP status from `{host_port}{path}`"))?;
    let resp_body = raw_resp[split_pos + 4..].to_vec();
    Ok((status, resp_body))
}

/// Send an HTTP/1.1 `POST` with JSON payload to a remote Hive gateway over pooled
/// Keep-Alive `APQT/1` encrypted transport (strict PQ-only; never downgrades to plaintext).
pub fn post_json_with_pq(
    endpoint: &str,
    path: &str,
    _token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    body: &[u8],
    timeout_ms: u64,
) -> Result<(u16, Vec<u8>), String> {
    let Some(cfg) = pq_cfg else {
        return Err(
            "post-quantum node identity not enrolled (run `anix-agent hive invite` or `anix-agent hive join <ticket>`)"
                .to_owned(),
        );
    };
    let host_port = parse_mesh_host_port(endpoint)?;
    let timeout = Duration::from_millis(timeout_ms.clamp(500, 30_000));
    if let Some(pool) = pq_pool {
        return pool.request_json(&host_port, "POST", path, body, cfg, timeout);
    }
    let one_shot = PqClientPool::new();
    one_shot.request_json(&host_port, "POST", path, body, cfg, timeout)
}

#[allow(clippy::too_many_arguments)]
fn post_typed_json_pq_ok<T: Serialize + ?Sized>(
    endpoint: &str,
    path: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    body: &T,
    timeout_ms: u64,
    label: &str,
) -> Result<(), String> {
    let payload =
        serde_json::to_vec(body).map_err(|e| format!("failed encoding {label} JSON: {e}"))?;
    let (status, resp_body) =
        post_json_with_pq(endpoint, path, token, pq_cfg, pq_pool, &payload, timeout_ms)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!(
            "{label} to `{endpoint}` failed (HTTP {status}): {}",
            String::from_utf8_lossy(&resp_body).trim()
        ))
    }
}

fn post_typed_json_expect<Req: Serialize, Resp: serde::de::DeserializeOwned>(
    endpoint: &str,
    path: &str,
    req: &Req,
    timeout_ms: u64,
    label: &str,
) -> Result<Resp, String> {
    let payload =
        serde_json::to_vec(req).map_err(|e| format!("failed encoding {label} JSON: {e}"))?;
    let (status, resp_body) = post_json(endpoint, path, None, &payload, timeout_ms)?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "{label} with `{endpoint}` failed (HTTP {status}): {}",
            String::from_utf8_lossy(&resp_body).trim()
        ));
    }
    serde_json::from_slice::<Resp>(&resp_body)
        .map_err(|e| format!("invalid {label} response from `{endpoint}`: {e}"))
}

/// Deliver a routed envelope to a remote Hive gateway via `POST /v1/envelope` (PQ-aware).
pub fn send_remote_envelope_pq(
    endpoint: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    envelope: &MaildirEnvelope,
    timeout_ms: u64,
) -> Result<(), String> {
    post_typed_json_pq_ok(
        endpoint,
        "/v1/envelope",
        token,
        pq_cfg,
        pq_pool,
        envelope,
        timeout_ms,
        "envelope delivery",
    )
}

/// Deliver a routed envelope to a remote Hive gateway via `POST /v1/envelope`.
pub fn send_remote_envelope(
    endpoint: &str,
    token: Option<&str>,
    envelope: &MaildirEnvelope,
    timeout_ms: u64,
) -> Result<(), String> {
    send_remote_envelope_pq(endpoint, token, None, None, envelope, timeout_ms)
}

/// Deliver a correlated reply back to a remote Hive gateway via `POST /v1/reply` (PQ-aware).
pub fn send_remote_reply_pq(
    endpoint: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    reply: &MaildirEnvelope,
    timeout_ms: u64,
) -> Result<(), String> {
    post_typed_json_pq_ok(
        endpoint,
        "/v1/reply",
        token,
        pq_cfg,
        pq_pool,
        reply,
        timeout_ms,
        "reply delivery",
    )
}

/// Deliver a correlated reply back to a remote Hive gateway via `POST /v1/reply`.
pub fn send_remote_reply(
    endpoint: &str,
    token: Option<&str>,
    reply: &MaildirEnvelope,
    timeout_ms: u64,
) -> Result<(), String> {
    send_remote_reply_pq(endpoint, token, None, None, reply, timeout_ms)
}

/// Perform a bidirectional gossip handshake with a seed gateway (`POST /v1/gossip`, PQ-aware)
/// using an explicit timeout (milliseconds).
pub fn gossip_with_seed_pq_timeout(
    seed_endpoint: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    mine: &PeerAnnouncement,
    timeout_ms: u64,
) -> Result<PeerAnnouncement, String> {
    let payload =
        serde_json::to_vec(mine).map_err(|e| format!("failed encoding gossip JSON: {e}"))?;
    let (status, resp_body) = post_json_with_pq(
        seed_endpoint,
        "/v1/gossip",
        token,
        pq_cfg,
        pq_pool,
        &payload,
        timeout_ms,
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "gossip with `{seed_endpoint}` failed (HTTP {status}): {}",
            String::from_utf8_lossy(&resp_body).trim()
        ));
    }
    serde_json::from_slice::<PeerAnnouncement>(&resp_body)
        .map_err(|e| format!("invalid gossip response from `{seed_endpoint}`: {e}"))
}

/// Perform a bidirectional gossip handshake with a seed gateway (`POST /v1/gossip`, PQ-aware).
pub fn gossip_with_seed_pq(
    seed_endpoint: &str,
    token: Option<&str>,
    pq_cfg: Option<&PqServerConfig>,
    pq_pool: Option<&PqClientPool>,
    mine: &PeerAnnouncement,
) -> Result<PeerAnnouncement, String> {
    gossip_with_seed_pq_timeout(seed_endpoint, token, pq_cfg, pq_pool, mine, 5_000)
}

/// Perform a bidirectional gossip handshake with a seed gateway (`POST /v1/gossip`).
pub fn gossip_with_seed(
    seed_endpoint: &str,
    token: Option<&str>,
    mine: &PeerAnnouncement,
) -> Result<PeerAnnouncement, String> {
    gossip_with_seed_pq(seed_endpoint, token, None, None, mine)
}

/// Send an encrypted `EnrollRequest` to an inviting admin's `POST /v1/enroll` endpoint.
pub fn enroll_with_seed(
    seed_endpoint: &str,
    req: &EnrollRequest,
    timeout_ms: u64,
) -> Result<hive_auth::EnrollResponse, String> {
    post_typed_json_expect(seed_endpoint, "/v1/enroll", req, timeout_ms, "enrollment")
}

/// Send an encrypted `EnrollRequest` through a Blind-E2E Relay Hub (`POST /v1/relay/enroll/{node_id}`)
/// when the inviting admin is behind NAT. The Relay cannot read the encrypted enrollment payload.
pub fn enroll_via_relay(
    relay_url: &str,
    issuer_node_id: &str,
    req: &EnrollRequest,
    timeout_ms: u64,
) -> Result<hive_auth::EnrollResponse, String> {
    let path = format!("/v1/relay/enroll/{issuer_node_id}");
    post_typed_json_expect(relay_url, &path, req, timeout_ms, "relay enrollment")
}

/// Push signed `SignedTrustRing` transitions to a peer (`POST /v1/trust`) over `APQT/1`.
pub fn push_trust_to_peer(
    peer_endpoint: &str,
    pq_cfg: &PqServerConfig,
    pq_pool: Option<&PqClientPool>,
    updates: &[SignedTrustRing],
) -> Result<(), String> {
    post_typed_json_pq_ok(
        peer_endpoint,
        "/v1/trust",
        None,
        Some(pq_cfg),
        pq_pool,
        updates,
        5_000,
        "TrustRing push",
    )
}

/// Push a signed `SignedCrl` revocation update to a peer (`POST /v1/crl`) over `APQT/1`.
pub fn push_crl_to_peer(
    peer_endpoint: &str,
    pq_cfg: &PqServerConfig,
    pq_pool: Option<&PqClientPool>,
    crl: &SignedCrl,
) -> Result<(), String> {
    post_typed_json_pq_ok(
        peer_endpoint,
        "/v1/crl",
        None,
        Some(pq_cfg),
        pq_pool,
        crl,
        5_000,
        "CRL push",
    )
}

/// Push a CA-signed cluster `SignedPolicy` update to a peer (`POST /v1/policy`) over `APQT/1`.
pub fn push_policy_to_peer(
    peer_endpoint: &str,
    pq_cfg: &PqServerConfig,
    pq_pool: Option<&PqClientPool>,
    policy: &SignedPolicy,
) -> Result<(), String> {
    post_typed_json_pq_ok(
        peer_endpoint,
        "/v1/policy",
        None,
        Some(pq_cfg),
        pq_pool,
        policy,
        5_000,
        "policy push",
    )
}
