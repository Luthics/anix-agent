//! Blind relay JSON. Signed objects are opaque by default. Consumers can substitute
//! hive-auth types for the generic parameters to decode directly into verifiable
//! objects without pulling crypto dependencies into this crate. Decoding alone
//! never authenticates a frame.

use alloc::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::enrollment::EnrollRequest;

/// Cryptographic proof sent by a node in response to [`RelayFrame::Challenge`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayRegisterProof<Cert = Value> {
    pub cert: Cert,
    /// ML-DSA-65 signature by `cert.payload.sign_pk` over `challenge_nonce || node_id`.
    pub sig_b64: String,
}

/// Optional key-establishment header included only on the FIRST packet of a pairwise E2E session
/// (or after hourly rekey / peer restart).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelaySessionInit<Cert = Value> {
    pub sender_cert: Cert,
    /// ML-KEM-768 ciphertext encapsulated to recipient's `NodeCert.kem_pk`.
    pub kem_ct_b64: String,
    /// Sender's ML-DSA-65 signature over `key_id || from_node || to_node || sha256(kem_ct)`.
    pub kex_sig_b64: String,
}

/// E2E encrypted payload forwarded opaquely by a blind Relay server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelaySealedEnvelope<Cert = Value> {
    pub version: u8,
    pub key_id: String,
    pub seq: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    /// Present only when establishing (or rotating) the pairwise session key.
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub init: Option<RelaySessionInit<Cert>>,
}

/// Directory record describing one node connected to the Relay hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPeerInfo<Cert = Value> {
    pub node_id: String,
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub advertise_addr: Option<String>,
    #[serde(default)]
    pub direct_reachable: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub taints: Vec<String>,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub last_seen_sec: u64,
    /// Monotonic Relay connection epoch assigned by `RelayHub` (`conn_id`) so peers detect
    /// daemon restarts/reconnects and automatically rekey their outbound E2E sessions.
    #[serde(default)]
    pub session_epoch: u64,
    /// Optional CA-signed Post-Quantum `NodeCert` (advertises ML-KEM-768 pubkey for blind E2E Relay).
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub cert: Option<Cert>,
}

/// Wire protocol exchanged over `/v1/relay/ws` (strict Post-Quantum & Blind-E2E only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayFrame<
    Cert = Value,
    Proof = RelayRegisterProof<Cert>,
    Sealed = RelaySealedEnvelope<Cert>,
    Request = EnrollRequest,
> {
    /// Sent immediately by Relay server on WebSocket connect to prevent `node_id` spoofing.
    /// Carries the hub's public `advertise_url` so local daemons connecting via `127.0.0.1`
    /// automatically learn and gossip the cluster-routable Relay URL.
    Challenge {
        nonce_b64: String,
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        advertise_url: Option<String>,
    },
    /// Authenticated post-quantum node registration proving ML-DSA-65 ownership of `cert.node_id`.
    RegisterAuth {
        proof: Box<Proof>,
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        advertise_addr: Option<String>,
        #[serde(default)]
        direct_reachable: bool,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        labels: BTreeMap<String, String>,
        #[serde(default)]
        taints: Vec<String>,
        #[serde(default)]
        os: String,
        #[serde(default)]
        arch: String,
    },
    Directory {
        peers: Vec<RelayPeerInfo<Cert>>,
    },
    /// Blind E2E-encrypted envelope forwarded opaquely by the Relay VPS (cannot read plaintext!).
    SealedDeliver {
        from_node: String,
        to_node: String,
        sealed: Box<Sealed>,
    },
    /// Blind E2E-encrypted reply forwarded opaquely by the Relay VPS.
    SealedReply {
        from_node: String,
        to_node: String,
        sealed: Box<Sealed>,
    },
    /// Blind E2E-encrypted Workbench HTTP/WS tunnel frame forwarded opaquely by the Relay VPS.
    SealedTunnel {
        from_node: String,
        to_node: String,
        sealed: Box<Sealed>,
    },
    /// Lightweight hint instructing a peer to drop its cached outbound E2E session and rekey
    /// (e.g. after the recipient restarted and cleared its in-memory inbound key cache).
    RekeyRequest {
        from_node: String,
        to_node: String,
    },
    /// Blind-E2E enrollment request forwarded by Relay to an online NAT-behind inviting admin.
    EnrollForward {
        req_id: String,
        request: Box<Request>,
    },
    /// Blind-E2E enrollment response returned by inviting admin to Relay HTTP caller.
    EnrollReply {
        req_id: String,
        status: u16,
        body: String,
    },
    Error {
        message: String,
    },
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Decrypted payload carried inside [`RelayFrame::SealedTunnel`] (never visible to Relay VPS).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelayTunnelPayload<Ring = Value, Crl = Value, Policy = Value> {
    HttpRequest {
        req_id: String,
        method: String,
        path_and_query: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body_b64: String,
    },
    HttpResponse {
        req_id: String,
        status: u16,
        headers: Vec<(String, String)>,
        body_b64: String,
    },
    WsOpen {
        stream_id: String,
        #[serde(default)]
        query: String,
        #[serde(default, skip_serializing_if = "is_false")]
        human_ingress: bool,
    },
    WsOpened {
        stream_id: String,
        ok: bool,
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    WsClientText {
        stream_id: String,
        text: String,
    },
    WsServerText {
        stream_id: String,
        text: String,
    },
    WsClose {
        stream_id: String,
    },
    /// Blind-E2E cluster governance update (`TrustRing`, `SignedCrl`, `SignedPolicy`).
    TrustSync {
        #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
        ring_updates: Vec<Ring>,
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        crl: Option<Crl>,
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        policy: Option<Policy>,
    },
}
