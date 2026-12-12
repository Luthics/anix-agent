//! Pluggable transport dispatcher:
//! - Built-in `maildir://` (or bare path, including Windows `C:\...`)
//! - Built-in `anixh://host:port` direct APQT/1 P2P Mesh link
//! - Built-in `anixr://<node_id>` outbound WebSocket DERP tunnel
//! - External executable plugins (`anix-hive-transport-<scheme>[.exe]`) speaking JSON over stdio

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use hive_auth::{PqClientPool, PqServerConfig};
use hive_router::{Endpoint, MaildirEnvelope};
use serde::{Deserialize, Serialize};

use crate::relay::RelayClientHandle;
use crate::{maildir, mesh_http};

/// Maximum HTTP submission timeout when attempting direct `anixh://` envelope delivery
/// while a connected Blind-E2E `anixr://` Relay fallback is available.
const DIRECT_SUBMIT_TIMEOUT_WITH_RELAY_MS: u64 = 4_000;
/// Maximum HTTP submission timeout when attempting direct `anixh://` envelope delivery
/// without a Relay fallback (`POST /v1/envelope` only enqueues and returns 202 Accepted).
const DIRECT_SUBMIT_TIMEOUT_MS: u64 = 10_000;

/// Outcome of delivering an outbound routed envelope to a next-hop `Endpoint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Delivered asynchronously; peer will send a correlated reply to `Anix-Reply-To`.
    AsyncAccepted,
    /// Direct `anixh://` delivery failed and the envelope was delivered over Blind-E2E `anixr://`
    /// Relay fallback instead.
    AsyncAcceptedViaRelay { direct_error: String },
    /// Transport plugin returned a synchronous reply immediately (e.g. HTTP/RPC bridge).
    SyncReply { exit_code: i32, body: String },
}

#[derive(Debug, Serialize)]
struct PluginRequest<'a> {
    op: &'static str,
    endpoint: &'a str,
    envelope: &'a MaildirEnvelope,
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
struct PluginResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    reply: Option<PluginReply>,
}

#[derive(Debug, Deserialize)]
struct PluginReply {
    #[serde(default)]
    exit_code: i32,
    #[serde(default)]
    body: String,
}

/// Dispatches outbound envelopes by `Endpoint` URI scheme.
#[derive(Debug, Clone, Default)]
pub struct TransportDispatcher {
    plugins_dir: Option<PathBuf>,
    mesh_token: Option<String>,
    local_node_id: Option<String>,
    pq_config: Option<Arc<PqServerConfig>>,
    pq_pool: Option<Arc<PqClientPool>>,
    relay: Option<RelayClientHandle>,
}

impl TransportDispatcher {
    pub fn new(plugins_dir: Option<PathBuf>, mesh_token: Option<String>) -> Self {
        Self {
            plugins_dir,
            mesh_token,
            local_node_id: None,
            pq_config: None,
            pq_pool: None,
            relay: None,
        }
    }

    pub fn with_local_node_id(mut self, node_id: impl Into<String>) -> Self {
        let id = node_id.into();
        if !id.is_empty() {
            self.local_node_id = Some(id);
        }
        self
    }

    pub fn with_pq(
        mut self,
        pq_config: Option<Arc<PqServerConfig>>,
        pq_pool: Option<Arc<PqClientPool>>,
    ) -> Self {
        self.pq_config = pq_config;
        self.pq_pool = pq_pool;
        self
    }

    pub fn set_pq(
        &mut self,
        pq_config: Option<Arc<PqServerConfig>>,
        pq_pool: Option<Arc<PqClientPool>>,
    ) {
        self.pq_config = pq_config;
        self.pq_pool = pq_pool;
    }

    pub fn with_relay(mut self, relay: Option<RelayClientHandle>) -> Self {
        self.relay = relay;
        self
    }

    pub fn set_mesh_token(&mut self, token: Option<String>) {
        self.mesh_token = token;
    }

    pub fn set_relay(&mut self, relay: Option<RelayClientHandle>) {
        self.relay = relay;
    }

    pub fn deliver(
        &self,
        endpoint: &Endpoint,
        envelope: &MaildirEnvelope,
        timeout_ms: u64,
    ) -> Result<DeliveryOutcome, String> {
        self.deliver_to_peer("", endpoint, envelope, timeout_ms)
    }

    /// Deliver an envelope to `peer_id` at `endpoint`, automatically falling back from direct
    /// `anixh://` P2P to the `anixr://` Relay/DERP WebSocket tunnel if direct delivery fails.
    pub fn deliver_to_peer(
        &self,
        peer_id: &str,
        endpoint: &Endpoint,
        envelope: &MaildirEnvelope,
        timeout_ms: u64,
    ) -> Result<DeliveryOutcome, String> {
        match endpoint.scheme() {
            None | Some("maildir") => {
                let target_dir = Path::new(endpoint.target());
                maildir::deliver_maildir(target_dir, envelope).map_err(|e| {
                    format!("maildir delivery to `{}` failed: {e}", target_dir.display())
                })?;
                Ok(DeliveryOutcome::AsyncAccepted)
            }
            Some("anixr") => {
                let target_node = if !endpoint.target().is_empty() {
                    endpoint.target()
                } else {
                    peer_id
                };
                let Some(ref relay) = self.relay else {
                    return Err(format!(
                        "cannot deliver to `anixr://{target_node}`: relay client not configured"
                    ));
                };
                relay.deliver(target_node, envelope.clone())?;
                Ok(DeliveryOutcome::AsyncAccepted)
            }
            Some("anixh") => {
                // Only shorten the direct submit cap when a connected Relay actually hosts `peer_id`.
                let has_relay_fallback = !peer_id.is_empty()
                    && self.relay.as_ref().is_some_and(|rc| rc.has_peer(peer_id));
                let submit_cap = if has_relay_fallback {
                    DIRECT_SUBMIT_TIMEOUT_WITH_RELAY_MS
                } else {
                    DIRECT_SUBMIT_TIMEOUT_MS
                };
                let submit_timeout_ms = if timeout_ms == 0 {
                    submit_cap
                } else {
                    timeout_ms.min(submit_cap)
                };
                match mesh_http::send_remote_envelope_pq(
                    endpoint.as_str(),
                    self.mesh_token.as_deref(),
                    self.pq_config.as_deref(),
                    self.pq_pool.as_deref(),
                    envelope,
                    submit_timeout_ms,
                ) {
                    Ok(()) => Ok(DeliveryOutcome::AsyncAccepted),
                    Err(direct_err) => {
                        // Do not fall back on remote HTTP 4xx (ACL/validation rejection) or on a
                        // read-response timeout for non-idempotent requests (where the remote side
                        // may have already queued execution before its 202 response timed out).
                        let is_client_rejection = direct_err.contains("(HTTP 400)")
                            || direct_err.contains("(HTTP 401)")
                            || direct_err.contains("(HTTP 403)");
                        let is_ambiguous_post_send_timeout =
                            !envelope.headers.extra.contains_key("idempotency-key")
                                && direct_err.contains("reading HTTP response");
                        // Direct-first + Blind-E2E Relay fallback (just like Tailscale DERP).
                        if !is_client_rejection
                            && !is_ambiguous_post_send_timeout
                            && has_relay_fallback
                            && let Some(ref relay) = self.relay
                        {
                            let mut relay_env = envelope.clone();
                            if let Some(ref self_id) = self.local_node_id
                                && relay_env.headers.reply_to.as_deref().is_some_and(|rt| {
                                    rt.starts_with("anixh://") || rt.starts_with("http://")
                                })
                            {
                                relay_env.headers.reply_to =
                                    Some(format!("anixr-reply://{self_id}"));
                            }
                            if relay.deliver(peer_id, relay_env).is_ok() {
                                return Ok(DeliveryOutcome::AsyncAcceptedViaRelay {
                                    direct_error: direct_err,
                                });
                            }
                        }
                        Err(direct_err)
                    }
                }
            }
            Some(scheme) => self.deliver_via_plugin(scheme, endpoint, envelope, timeout_ms),
        }
    }

    fn deliver_via_plugin(
        &self,
        scheme: &str,
        endpoint: &Endpoint,
        envelope: &MaildirEnvelope,
        timeout_ms: u64,
    ) -> Result<DeliveryOutcome, String> {
        let bin = self.resolve_plugin_bin(scheme)?;
        let req = PluginRequest {
            op: "deliver",
            endpoint: endpoint.as_str(),
            envelope,
            timeout_ms,
        };
        let encoded = serde_json::to_vec(&req)
            .map_err(|e| format!("failed serializing plugin request: {e}"))?;

        let mut child = Command::new(&bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed spawning transport plugin `{}`: {e}", bin.display()))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&encoded)
                .and_then(|()| stdin.write_all(b"\n"))
                .map_err(|e| format!("failed writing to plugin `{}`: {e}", bin.display()))?;
        }

        let output = child
            .wait_with_output()
            .map_err(|e| format!("failed waiting on plugin `{}`: {e}", bin.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "transport plugin `{}` exited with {}: {}",
                bin.display(),
                output.status,
                stderr.trim()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let resp: PluginResponse = serde_json::from_str(stdout.trim()).map_err(|e| {
            format!(
                "invalid JSON response from plugin `{}`: {e} (raw: `{}`)",
                bin.display(),
                stdout.trim()
            )
        })?;

        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| format!("plugin `{}` reported ok=false", bin.display())));
        }

        match resp.reply {
            Some(r) => Ok(DeliveryOutcome::SyncReply {
                exit_code: r.exit_code,
                body: r.body,
            }),
            None => Ok(DeliveryOutcome::AsyncAccepted),
        }
    }

    fn resolve_plugin_bin(&self, scheme: &str) -> Result<PathBuf, String> {
        let clean_scheme = scheme.to_ascii_lowercase();
        if !clean_scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!("invalid transport scheme `{scheme}`"));
        }
        let base_name = format!("anix-hive-transport-{clean_scheme}");
        let names: Vec<String> = if cfg!(windows) {
            vec![format!("{base_name}.exe"), base_name]
        } else {
            vec![base_name]
        };

        if let Some(ref dir) = self.plugins_dir {
            for name in &names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path_var) {
                for name in &names {
                    let candidate = entry.join(name);
                    if candidate.is_file() {
                        return Ok(candidate);
                    }
                }
            }
        }
        Err(format!(
            "no transport plugin `anix-hive-transport-{clean_scheme}` found in plugins-dir or PATH"
        ))
    }
}
