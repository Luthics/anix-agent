//! Pluggable transport dispatcher:
//! - Built-in `maildir://` (or bare path, including Windows `C:\...`)
//! - Built-in `anixh://host:port` (or legacy `hive://host:port`) direct HTTP/1.1 P2P Mesh link
//! - Built-in `relay://<node_id>` outbound WebSocket DERP tunnel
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

/// Outcome of delivering an outbound routed envelope to a next-hop `Endpoint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Delivered asynchronously; peer will send a correlated reply to `Anix-Reply-To`.
    AsyncAccepted,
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
    pq_config: Option<Arc<PqServerConfig>>,
    pq_pool: Option<Arc<PqClientPool>>,
    relay: Option<RelayClientHandle>,
}

impl TransportDispatcher {
    pub fn new(plugins_dir: Option<PathBuf>, mesh_token: Option<String>) -> Self {
        Self {
            plugins_dir,
            mesh_token,
            pq_config: None,
            pq_pool: None,
            relay: None,
        }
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
    /// `hive://` P2P HTTP to the Relay/DERP WebSocket tunnel if direct HTTP fails.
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
            Some("relay") => {
                let target_node = if !endpoint.target().is_empty() {
                    endpoint.target()
                } else {
                    peer_id
                };
                let Some(ref relay) = self.relay else {
                    return Err(format!(
                        "cannot deliver to `relay://{target_node}`: relay client not configured"
                    ));
                };
                relay.deliver(target_node, envelope.clone())?;
                Ok(DeliveryOutcome::AsyncAccepted)
            }
            Some("anixh") | Some("hive") => {
                match mesh_http::send_remote_envelope_pq(
                    endpoint.as_str(),
                    self.mesh_token.as_deref(),
                    self.pq_config.as_deref(),
                    self.pq_pool.as_deref(),
                    envelope,
                    timeout_ms,
                ) {
                    Ok(()) => Ok(DeliveryOutcome::AsyncAccepted),
                    Err(direct_err) => {
                        // Direct-first + DERP fallback (just like Tailscale!).
                        if !peer_id.is_empty()
                            && let Some(ref relay) = self.relay
                            && relay.is_connected()
                            && relay.deliver(peer_id, envelope.clone()).is_ok()
                        {
                            return Ok(DeliveryOutcome::AsyncAccepted);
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
