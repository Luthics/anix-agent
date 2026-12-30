//! Shared Hyper HTTP/1.1 keep-alive connection pool, online desktop-peer discovery, and
//! pooled remote-node HTTP/JSON transport (Direct TCP / `APQT/1` + Blind-E2E Relay fallback).

use std::hash::Hash;

use super::*;

pub(super) const DIRECT_POOL_IDLE_TTL: Duration = Duration::from_secs(50);
pub(super) const DIRECT_POOL_MAX_PER_ADDR: usize = 4;
pub(super) const DIRECT_COOLDOWN_DURATION: Duration = Duration::from_secs(45);
pub(super) const DIRECT_CONNECT_TIMEOUT_WITH_RELAY: Duration = Duration::from_millis(1200);
pub(super) const DIRECT_CONNECT_TIMEOUT_NO_RELAY: Duration = Duration::from_secs(6);
pub(super) const DIRECT_PQ_TIMEOUT_WITH_RELAY: Duration = Duration::from_millis(1800);
pub(super) const DIRECT_PQ_TIMEOUT_NO_RELAY: Duration = Duration::from_secs(8);

/// Lightweight process-wide cooldown state machine for unreachable direct TCP / `APQT/1`
/// addresses when a warm Blind-E2E Relay fallback exists.
///
/// - When `has_relay == false`, direct dialing is NEVER skipped (and full 6s/8s timeouts apply).
/// - When `has_relay == true`, tighter 1.2s TCP / 1.8s PQ budgets prevent multi-second blackholes,
///   and any direct connect/handshake failure puts that `addr` into a 45s cooldown so subsequent
///   requests route over Relay instantaneously; after 45s, direct dialing is re-probed once and
///   restored immediately upon success.
pub(super) struct DirectPathCooldown {
    cooldown: Duration,
    failed_until: StdMutex<HashMap<String, Instant>>,
}

impl DirectPathCooldown {
    pub(super) fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            failed_until: StdMutex::new(HashMap::new()),
        }
    }

    pub(super) fn should_try_direct(&self, addr: &str, has_relay: bool) -> bool {
        self.should_try_direct_at(addr, has_relay, Instant::now())
    }

    pub(super) fn should_try_direct_at(&self, addr: &str, has_relay: bool, now: Instant) -> bool {
        if !has_relay {
            return true;
        }
        let Ok(mut map) = self.failed_until.lock() else {
            return true;
        };
        match map.get(addr).copied() {
            Some(until) if now < until => false,
            Some(_) => {
                map.remove(addr);
                true
            }
            None => true,
        }
    }

    pub(super) fn record_direct_failure(&self, addr: &str) {
        self.record_direct_failure_at(addr, Instant::now());
    }

    pub(super) fn record_direct_failure_at(&self, addr: &str, now: Instant) {
        if let Ok(mut map) = self.failed_until.lock() {
            if map.len() >= 64 {
                map.retain(|_, until| now < *until);
            }
            map.insert(addr.to_owned(), now + self.cooldown);
        }
    }

    pub(super) fn record_direct_success(&self, addr: &str) {
        if let Ok(mut map) = self.failed_until.lock() {
            map.remove(addr);
        }
    }
}

pub(super) fn direct_path_cooldown() -> &'static DirectPathCooldown {
    static COOLDOWN: OnceLock<DirectPathCooldown> = OnceLock::new();
    COOLDOWN.get_or_init(|| DirectPathCooldown::new(DIRECT_COOLDOWN_DURATION))
}

/// Return `(tcp_connect_timeout, pq_handshake_timeout)` for direct dialing.
pub(super) fn direct_timeouts(has_relay: bool) -> (Duration, Duration) {
    if has_relay {
        (DIRECT_CONNECT_TIMEOUT_WITH_RELAY, DIRECT_PQ_TIMEOUT_WITH_RELAY)
    } else {
        (DIRECT_CONNECT_TIMEOUT_NO_RELAY, DIRECT_PQ_TIMEOUT_NO_RELAY)
    }
}

pub(super) type Http1Sender = hyper::client::conn::http1::SendRequest<Body>;

/// Generic Hyper HTTP/1.1 keep-alive connection pool keyed by `K` (e.g. remote node address
/// or local plugin service port).
pub(super) struct HyperKeepAlivePool<K> {
    idle: StdMutex<HashMap<K, Vec<(Instant, Http1Sender)>>>,
    idle_ttl: Duration,
    max_per_key: usize,
}

impl<K: Eq + Hash> HyperKeepAlivePool<K> {
    pub(super) fn new(idle_ttl: Duration, max_per_key: usize) -> Self {
        Self {
            idle: StdMutex::new(HashMap::new()),
            idle_ttl,
            max_per_key,
        }
    }

    pub(super) async fn checkout(&self, key: &K) -> Option<Http1Sender> {
        let now = Instant::now();
        loop {
            let candidate = {
                let mut map = self.idle.lock().ok()?;
                let list = map.get_mut(key)?;
                list.retain(|(ts, s)| {
                    now.saturating_duration_since(*ts) < self.idle_ttl && !s.is_closed()
                });
                let popped = list.pop().map(|(_, s)| s);
                if list.is_empty() {
                    map.remove(key);
                }
                popped
            };
            let mut sender = candidate?;
            if sender.ready().await.is_ok() && !sender.is_closed() {
                return Some(sender);
            }
        }
    }

    pub(super) fn checkin(&self, key: K, sender: Http1Sender) {
        if sender.is_closed() {
            return;
        }
        if let Ok(mut map) = self.idle.lock() {
            let now = Instant::now();
            let list = map.entry(key).or_default();
            list.retain(|(ts, s)| {
                now.saturating_duration_since(*ts) < self.idle_ttl && !s.is_closed()
            });
            if list.len() < self.max_per_key {
                list.push((now, sender));
            }
        }
    }

    pub(super) fn evict(&self, key: &K) {
        if let Ok(mut map) = self.idle.lock() {
            map.remove(key);
        }
    }
}

/// Streaming response body wrapper that returns its keep-alive Hyper sender back to `pool`
/// once the upstream body reaches EOF.
pub(super) struct PooledHttpBody<K: Eq + Hash + Clone + Unpin + Send + 'static> {
    inner: hyper::body::Incoming,
    pool: Arc<HyperKeepAlivePool<K>>,
    key: K,
    sender: Option<Http1Sender>,
    eof: bool,
}

impl<K: Eq + Hash + Clone + Unpin + Send + 'static> PooledHttpBody<K> {
    fn maybe_return(&mut self) {
        if self.eof
            && let Some(sender) = self.sender.take()
        {
            self.pool.checkin(self.key.clone(), sender);
        }
    }
}

impl<K: Eq + Hash + Clone + Unpin + Send + 'static> Drop for PooledHttpBody<K> {
    fn drop(&mut self) {
        self.maybe_return();
    }
}

impl<K: Eq + Hash + Clone + Unpin + Send + 'static> hyper::body::Body for PooledHttpBody<K> {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let res = Pin::new(&mut self.inner).poll_frame(cx);
        match &res {
            Poll::Ready(None) => {
                self.eof = true;
                self.maybe_return();
            }
            Poll::Ready(Some(Ok(_))) if self.inner.is_end_stream() => {
                self.eof = true;
                self.maybe_return();
            }
            Poll::Ready(Some(Err(_))) => {
                self.sender = None;
            }
            _ => {}
        }
        res
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Strip hop-by-hop response headers and return the Hyper sender to `pool` immediately (when the
/// body is already complete) or upon stream EOF via [`PooledHttpBody`].
pub(super) fn wrap_pooled_http_response<K: Eq + Hash + Clone + Unpin + Send + 'static>(
    resp: hyper::Response<hyper::body::Incoming>,
    pool: &Arc<HyperKeepAlivePool<K>>,
    key: K,
    sender: Http1Sender,
) -> Response {
    let (mut resp_parts, resp_body) = resp.into_parts();
    let server_wants_close = resp_parts
        .headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
    resp_parts
        .headers
        .retain(|name, _| !is_hop_by_hop_hdr(name));
    if server_wants_close || sender.is_closed() {
        return Response::from_parts(resp_parts, Body::new(resp_body));
    }
    if resp_body.is_end_stream() {
        pool.checkin(key, sender);
        return Response::from_parts(resp_parts, Body::new(resp_body));
    }
    let wrapped = PooledHttpBody {
        inner: resp_body,
        pool: Arc::clone(pool),
        key,
        sender: Some(sender),
        eof: false,
    };
    Response::from_parts(resp_parts, Body::new(wrapped))
}

pub(super) fn direct_http_pool() -> &'static Arc<HyperKeepAlivePool<String>> {
    static POOL: OnceLock<Arc<HyperKeepAlivePool<String>>> = OnceLock::new();
    POOL.get_or_init(|| {
        Arc::new(HyperKeepAlivePool::new(
            DIRECT_POOL_IDLE_TTL,
            DIRECT_POOL_MAX_PER_ADDR,
        ))
    })
}

pub(super) async fn connect_direct_http_sender(
    node_id: &str,
    addr: &str,
    connect_timeout: Duration,
    pq_timeout: Duration,
    pq_cfg: Option<Arc<hive_auth::PqServerConfig>>,
) -> Result<Http1Sender, (StatusCode, String)> {
    match tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(addr)).await {
        Ok(Ok(tcp)) => {
            let _ = tcp.set_nodelay(true);
            if let Some(pq_cfg) = pq_cfg {
                match tokio::time::timeout(pq_timeout, connect_pq_async(tcp, &pq_cfg)).await {
                    Ok(Ok(pq_stream)) => {
                        let io = hyper_util::rt::TokioIo::new(pq_stream);
                        match hyper::client::conn::http1::handshake(io).await {
                            Ok((s, conn)) => {
                                tokio::spawn(async move {
                                    let _ = conn.await;
                                });
                                Ok(s)
                            }
                            Err(err) => Err((
                                StatusCode::BAD_GATEWAY,
                                format!("HTTP handshake with node `{node_id}` failed: {err}"),
                            )),
                        }
                    }
                    Ok(Err(err)) => Err((
                        StatusCode::BAD_GATEWAY,
                        format!("APQT/1 PQ handshake with node `{node_id}` failed: {err}"),
                    )),
                    Err(_) => Err((
                        StatusCode::GATEWAY_TIMEOUT,
                        format!("APQT/1 PQ handshake with node `{node_id}` timed out"),
                    )),
                }
            } else {
                let io = hyper_util::rt::TokioIo::new(tcp);
                match hyper::client::conn::http1::handshake(io).await {
                    Ok((s, conn)) => {
                        tokio::spawn(async move {
                            let _ = conn.await;
                        });
                        Ok(s)
                    }
                    Err(err) => Err((
                        StatusCode::BAD_GATEWAY,
                        format!("handshake with node `{node_id}` failed: {err}"),
                    )),
                }
            }
        }
        Ok(Err(err)) => Err((
            StatusCode::BAD_GATEWAY,
            format!("cannot connect to node `{node_id}` ({addr}): {err}"),
        )),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            format!("timed out connecting to node `{node_id}` ({addr})"),
        )),
    }
}

pub(super) fn build_proxy_upstream_request(
    method: &hyper::Method,
    upstream_uri: &Uri,
    src_headers: &HeaderMap,
    addr: &str,
    token: Option<&str>,
    human_ingress: bool,
    body: Body,
) -> Option<hyper::Request<Body>> {
    let mut out_req = hyper::Request::builder()
        .method(method.clone())
        .uri(upstream_uri.clone());
    if let Some(hdrs) = out_req.headers_mut() {
        for (name, val) in src_headers {
            let lower = name.as_str().to_ascii_lowercase();
            if !is_hop_by_hop_hdr(name)
                && name != header::HOST
                && name != header::AUTHORIZATION
                && lower != "x-hive-token"
                && lower != "x-anix-verified-caller"
                && lower != "x-anix-verified-role"
                && lower != "x-anix-ingress"
                && lower != "x-anix-acl-plugin-access"
                && !lower.starts_with("x-anix-plugin-")
                && lower != "x-anix-caller"
            {
                hdrs.append(name.clone(), val.clone());
            }
        }
        if human_ingress {
            hdrs.insert(
                HeaderName::from_static("x-anix-ingress"),
                HeaderValue::from_static("human"),
            );
        }
        if let Ok(hv) = HeaderValue::from_str(addr) {
            hdrs.insert(header::HOST, hv);
        }
        if let Some(tok) = token {
            if let Ok(hv) = HeaderValue::from_str(tok) {
                hdrs.insert(HeaderName::from_static("x-hive-token"), hv);
            }
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                hdrs.insert(header::AUTHORIZATION, hv);
            }
        }
        hdrs.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    }
    out_req.body(body).ok()
}

/// Return all currently reachable desktop/server Hive peers (`anixh://` or `anixr://`,
/// excluding IoT/MCU and mobile edge devices).
pub(super) fn online_desktop_peers(hive: &HiveWebState) -> Vec<anix_hive::TopologyPeerView> {
    hive.mesh_shared
        .topology_snapshot()
        .peers
        .into_iter()
        .filter(|p| {
            (p.endpoint.starts_with("anixh://") || p.endpoint.starts_with("anixr://"))
                && !anix_hive::is_edge_device_peer(&p.id, &p.capabilities, &p.labels)
        })
        .collect()
}

/// Return IDs of all reachable desktop/server Hive peers.
pub(super) fn online_desktop_peer_ids(hive: &HiveWebState) -> Vec<String> {
    online_desktop_peers(hive)
        .into_iter()
        .map(|p| p.id)
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum DirectHttpFailure {
    /// Failed before transmitting request bytes (safe to fall back to Relay for any method).
    BeforeSend(String),
    /// Failed while transmitting or reading response bytes (safe to retry/fallback ONLY for idempotent methods).
    AfterSend(String),
}

fn is_idempotent_http_method(method: &hyper::Method) -> bool {
    matches!(method, &hyper::Method::GET | &hyper::Method::HEAD)
}

/// Execute one HTTP request over a pooled Hyper keep-alive connection, retrying ONCE on a fresh
/// socket strictly for idempotent (`GET`/`HEAD`) requests when a pooled idle socket fails.
async fn send_direct_http_once_or_retry<FConnect, Fut, FBuild>(
    pool: &Arc<HyperKeepAlivePool<String>>,
    pool_key: &str,
    is_idempotent: bool,
    max_body_bytes: usize,
    connect: FConnect,
    make_req: FBuild,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), DirectHttpFailure>
where
    FConnect: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<Http1Sender, (StatusCode, String)>>,
    FBuild: Fn() -> Option<hyper::Request<Body>>,
{
    let pooled = pool.checkout(&pool_key.to_owned()).await;
    let used_pooled = pooled.is_some();
    let mut sender = match pooled {
        Some(s) => s,
        None => connect()
            .await
            .map_err(|(_, msg)| DirectHttpFailure::BeforeSend(msg))?,
    };
    let req = make_req().ok_or_else(|| DirectHttpFailure::BeforeSend("build request failed".into()))?;
    let first_resp = sender.send_request(req).await;
    let (active_sender, resp_res) = match first_resp {
        Ok(r) => (sender, Ok(r)),
        Err(_) if used_pooled && is_idempotent => {
            let mut fresh = connect()
                .await
                .map_err(|(_, msg)| DirectHttpFailure::AfterSend(msg))?;
            let retry_req = make_req()
                .ok_or_else(|| DirectHttpFailure::AfterSend("build request failed".into()))?;
            let r = fresh
                .send_request(retry_req)
                .await
                .map_err(|e| format!("request failed: {e}"));
            (fresh, r)
        }
        Err(e) => (sender, Err(format!("request failed: {e}"))),
    };
    let resp = resp_res.map_err(DirectHttpFailure::AfterSend)?;
    let (resp_parts, resp_body) = resp.into_parts();
    let server_wants_close = resp_parts
        .headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
    let body_bytes = axum::body::to_bytes(Body::new(resp_body), max_body_bytes)
        .await
        .map_err(|e| DirectHttpFailure::AfterSend(format!("reading response body failed: {e}")))?;
    if !server_wants_close && !active_sender.is_closed() {
        pool.checkin(pool_key.to_owned(), active_sender);
    }
    Ok((resp_parts.status, resp_parts.headers, body_bytes.to_vec()))
}

/// Execute an HTTP request against a remote node's `/v1/workbench/<api_path>` endpoint over
/// the pooled keep-alive direct TCP/`APQT/1` pool, falling back to Blind-E2E Relay when direct
/// dialing is unavailable or fails (and on post-send/body failures strictly for idempotent
/// `GET`/`HEAD` requests so non-idempotent `POST`/`PUT`/`DELETE` calls are never duplicated).
#[allow(clippy::too_many_arguments)]
pub(super) async fn call_remote_node_http(
    hive: &HiveWebState,
    node_id: &str,
    method: &str,
    api_path: &str,
    extra_headers: &HeaderMap,
    payload: &[u8],
    human_ingress: bool,
    relay_timeout: Duration,
    max_body_bytes: usize,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), String> {
    let shared = Arc::clone(&hive.mesh_shared);
    let target = node_id.to_owned();
    let direct_addr =
        tokio::task::spawn_blocking(move || anix_hive::resolve_node_http_addr(&shared, &target))
            .await
            .ok()
            .flatten();
    let relay_fallback = hive
        .mesh_shared
        .relay_client()
        .filter(|r| r.has_peer(node_id));

    if direct_addr.is_none() && relay_fallback.is_none() {
        return Err(format!("node `{node_id}` is unreachable"));
    }

    let clean_path = api_path.trim_start_matches('/');
    let hyper_method = method
        .parse::<hyper::Method>()
        .map_err(|e| format!("invalid HTTP method `{method}`: {e}"))?;
    let is_idempotent = is_idempotent_http_method(&hyper_method);

    let has_relay = relay_fallback.is_some();
    let cooldown = direct_path_cooldown();
    if let Some(ref addr) = direct_addr
        && cooldown.should_try_direct(addr, has_relay)
    {
        let (connect_timeout, pq_timeout) = direct_timeouts(has_relay);
        let uri = format!("/v1/workbench/{clean_path}")
            .parse::<Uri>()
            .map_err(|e| format!("invalid URI: {e}"))?;
        let pq_cfg = hive.mesh_shared.pq_config();
        let hive_token = hive.mesh_shared.token();
        let pool = direct_http_pool();
        let pool_key = format!("{}|{}", addr, if pq_cfg.is_some() { "pq" } else { "plain" });

        match send_direct_http_once_or_retry(
            pool,
            &pool_key,
            is_idempotent,
            max_body_bytes,
            || {
                let pq = pq_cfg.clone();
                let pk = pool_key.clone();
                async move {
                    match connect_direct_http_sender(node_id, addr, connect_timeout, pq_timeout, pq)
                        .await
                    {
                        Ok(sender) => {
                            cooldown.record_direct_success(addr);
                            Ok(sender)
                        }
                        Err(err) => {
                            cooldown.record_direct_failure(addr);
                            pool.evict(&pk);
                            Err(err)
                        }
                    }
                }
            },
            || {
                build_proxy_upstream_request(
                    &hyper_method,
                    &uri,
                    extra_headers,
                    addr,
                    hive_token.as_deref(),
                    human_ingress,
                    Body::from(payload.to_vec()),
                )
            },
        )
        .await
        {
            Ok(resp) => return Ok(resp),
            Err(DirectHttpFailure::BeforeSend(err)) => {
                if relay_fallback.is_none() {
                    return Err(err);
                }
            }
            Err(DirectHttpFailure::AfterSend(err)) => {
                if !is_idempotent || relay_fallback.is_none() {
                    return Err(err);
                }
            }
        }
    }

    if let Some(relay) = relay_fallback {
        let mut hdrs = Vec::with_capacity(extra_headers.len() + usize::from(human_ingress));
        for (name, val) in extra_headers {
            if let Ok(v) = val.to_str() {
                hdrs.push((name.as_str().to_owned(), v.to_owned()));
            }
        }
        if human_ingress {
            hdrs.push(("x-anix-ingress".to_owned(), "human".to_owned()));
        }
        let resp = relay
            .tunnel_http(
                node_id,
                method.to_owned(),
                format!("/{clean_path}"),
                hdrs,
                payload.to_vec(),
                relay_timeout,
            )
            .await?;
        let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut resp_headers = HeaderMap::new();
        for (k, v) in resp.headers {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                resp_headers.append(hn, hv);
            }
        }
        return Ok((status, resp_headers, resp.body));
    }

    Err(format!("failed connecting to `{node_id}`"))
}

/// Send an internal JSON HTTP request to a remote Hive node over pooled `APQT/1` or Blind-E2E
/// Relay, returning the raw response bytes on HTTP 2xx.
pub(super) async fn call_internal_json_on_remote_node(
    hive: &HiveWebState,
    node_id: &str,
    method: &str,
    api_path: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let (status, _, body) = call_remote_node_http(
        hive,
        node_id,
        method,
        api_path,
        &hdrs,
        payload,
        false,
        Duration::from_secs(20),
        1024 * 1024,
    )
    .await?;
    if status.is_success() {
        return Ok(body);
    }
    let msg = String::from_utf8_lossy(&body);
    Err(format!("HTTP {}: {}", status.as_u16(), msg.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn idempotent_method_classification() {
        assert!(is_idempotent_http_method(&hyper::Method::GET));
        assert!(is_idempotent_http_method(&hyper::Method::HEAD));
        assert!(!is_idempotent_http_method(&hyper::Method::POST));
        assert!(!is_idempotent_http_method(&hyper::Method::PUT));
        assert!(!is_idempotent_http_method(&hyper::Method::DELETE));
    }

    #[test]
    fn direct_timeouts_tighten_with_relay_and_preserve_full_budget_without_relay() {
        assert_eq!(
            direct_timeouts(true),
            (Duration::from_millis(1200), Duration::from_millis(1800))
        );
        assert_eq!(
            direct_timeouts(false),
            (Duration::from_secs(6), Duration::from_secs(8))
        );
    }

    #[test]
    fn direct_path_cooldown_skips_when_relay_present_never_skips_without_relay_and_recovers() {
        let cd = DirectPathCooldown::new(Duration::from_secs(45));
        let t0 = Instant::now();
        let addr = "100.64.0.9:19001";

        // Initially direct dialing is always allowed.
        assert!(cd.should_try_direct_at(addr, true, t0));
        assert!(cd.should_try_direct_at(addr, false, t0));

        // After direct connect/PQ failure, relay-capable calls skip straight to Relay for 45s.
        cd.record_direct_failure_at(addr, t0);
        assert!(!cd.should_try_direct_at(addr, true, t0 + Duration::from_secs(1)));
        assert!(!cd.should_try_direct_at(addr, true, t0 + Duration::from_secs(44)));
        // Without a relay fallback, direct dialing is NEVER skipped even during cooldown.
        assert!(cd.should_try_direct_at(addr, false, t0 + Duration::from_secs(10)));
        // Unrelated addresses are unaffected.
        assert!(cd.should_try_direct_at("100.64.0.4:19001", true, t0 + Duration::from_secs(1)));

        // Once 45s expires, direct probing resumes automatically.
        assert!(cd.should_try_direct_at(addr, true, t0 + Duration::from_secs(45)));

        // A new failure followed by an explicit success clears cooldown immediately.
        let t1 = t0 + Duration::from_secs(50);
        cd.record_direct_failure_at(addr, t1);
        assert!(!cd.should_try_direct_at(addr, true, t1 + Duration::from_secs(5)));
        cd.record_direct_success(addr);
        assert!(cd.should_try_direct_at(addr, true, t1 + Duration::from_secs(6)));
    }

    #[tokio::test]
    async fn pooled_retry_runs_for_get_and_never_retries_post() {
        // Spawn a mock TCP server that serves 1 OK response on a keep-alive connection,
        // then aborts the next request on that same socket (simulating a stale/dropping conn),
        // while succeeding on any fresh connection.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let req_count = Arc::new(AtomicUsize::new(0));
        let srv_count = Arc::clone(&req_count);

        let srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let c = Arc::clone(&srv_count);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    // First request on this TCP socket succeeds with keep-alive.
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    c.fetch_add(1, Ordering::SeqCst);
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                        )
                        .await;
                    // Second request on the SAME socket: read it and immediately drop socket!
                    let n2 = sock.read(&mut buf).await.unwrap_or(0);
                    if n2 > 0 {
                        c.fetch_add(1, Ordering::SeqCst);
                    }
                    drop(sock);
                });
            }
        });

        let pool = Arc::new(HyperKeepAlivePool::<String>::new(
            Duration::from_secs(30),
            4,
        ));
        let key = format!("{addr}|plain");
        let uri: Uri = "/test".parse().unwrap();
        let empty_hdrs = HeaderMap::new();

        // 1. Prime pool with a GET (req_count -> 1, connection returned to pool).
        let (st, _, body) = send_direct_http_once_or_retry(
            &pool,
            &key,
            true,
            1024,
            || connect_direct_http_sender("test", &addr, Duration::from_secs(2), Duration::from_secs(2), None),
            || {
                build_proxy_upstream_request(
                    &hyper::Method::GET,
                    &uri,
                    &empty_hdrs,
                    &addr,
                    None,
                    false,
                    Body::empty(),
                )
            },
        )
        .await
        .expect("initial GET succeeds");
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, b"ok");
        assert_eq!(req_count.load(Ordering::SeqCst), 1);

        // 2. Second GET hits the pooled socket (dropped by server) -> retries ONCE on fresh socket!
        let (st2, _, body2) = send_direct_http_once_or_retry(
            &pool,
            &key,
            true,
            1024,
            || connect_direct_http_sender("test", &addr, Duration::from_secs(2), Duration::from_secs(2), None),
            || {
                build_proxy_upstream_request(
                    &hyper::Method::GET,
                    &uri,
                    &empty_hdrs,
                    &addr,
                    None,
                    false,
                    Body::empty(),
                )
            },
        )
        .await
        .expect("GET retries on stale pooled socket");
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(body2, b"ok");
        assert_eq!(req_count.load(Ordering::SeqCst), 3);

        // 3. Now a POST reuses the fresh pooled socket (dropped by server on 2nd req):
        //    MUST fail with AfterSend and MUST NOT retry (req_count increments by 1, not 2!).
        let post_res = send_direct_http_once_or_retry(
            &pool,
            &key,
            false,
            1024,
            || connect_direct_http_sender("test", &addr, Duration::from_secs(2), Duration::from_secs(2), None),
            || {
                build_proxy_upstream_request(
                    &hyper::Method::POST,
                    &uri,
                    &empty_hdrs,
                    &addr,
                    None,
                    false,
                    Body::from("hello"),
                )
            },
        )
        .await;
        assert!(matches!(post_res, Err(DirectHttpFailure::AfterSend(_))));
        assert_eq!(
            req_count.load(Ordering::SeqCst),
            4,
            "non-idempotent POST must never be retried after transmission"
        );

        srv.abort();
    }
}
