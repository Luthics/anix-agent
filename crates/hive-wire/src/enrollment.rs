//! Enrollment JSON only. Token encoding, decryption and verification belong to hive-auth.

use alloc::string::String;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketPayload {
    #[serde(rename = "v")]
    pub version: u8,
    #[serde(rename = "id")]
    pub ticket_id: String,
    /// Direct seed `host:port` where `POST /v1/enroll` is served (may be empty for Relay-only).
    #[serde(rename = "a")]
    pub seed_addr: String,
    /// Optional public Blind-E2E Relay URL for NAT-traversing enrollment fallback.
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Inviting admin's `node_id` on the Relay (used with `relay_url`).
    #[serde(rename = "n", default, skip_serializing_if = "Option::is_none")]
    pub issuer_node_id: Option<String>,
    /// 64-char hex immutable cluster genesis fingerprint (pinned anti-MITM).
    #[serde(rename = "fp")]
    pub cluster_fp: String,
    /// 256-bit CSPRNG one-time enrollment secret (base64url).
    #[serde(rename = "s")]
    pub secret_b64: String,
    #[serde(rename = "e")]
    pub expires_at: u64,
}

/// Compact Post-Quantum Enrollment Ticket encoded as `anixjoin1_<base64url(json)>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentTicket {
    #[serde(flatten)]
    pub payload: TicketPayload,
}

/// Encrypted enrollment request sent by a joining node to `POST /v1/enroll` (or Relay enroll).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub version: u8,
    pub ticket_id: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    /// Client's ML-KEM-768 public key so the inviting admin encapsulates `EnrollResponse` back.
    pub client_kem_pk_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollPlaintext {
    pub node_id: String,
    pub sign_pk_b64: String,
    pub kem_pk_b64: String,
    /// Proof-of-possession signature by joining node's ML-DSA-65 private key over
    /// `ticket_id || node_id || kem_pk_b64`.
    pub pop_sig_b64: String,
}

/// Encrypted enrollment response returned by `POST /v1/enroll` (or Relay enroll).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub version: u8,
    pub kem_ct_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Decrypted join result. Substitute hive-auth's signed types when validating.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrolledBundle<
    Chain = serde_json::Value,
    Cert = serde_json::Value,
    Crl = serde_json::Value,
    Policy = serde_json::Value,
> {
    pub trust_chain: Chain,
    pub node_cert: Cert,
    pub crl: Crl,
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
}
