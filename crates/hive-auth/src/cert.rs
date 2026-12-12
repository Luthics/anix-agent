//! Leaderless Multi-Admin Post-Quantum Trust Ring (ML-DSA-65 + ML-KEM-768),
//! Peer-Issued Node Certificates, Monotonic CRLs & ACL Policies, Single-Use Enrollment Tickets,
//! Caching Verifier, and `0600` Identity Store.
//!
//! # Leaderless Hive Security Model
//! - **Zero single-point Root CA**: there is NO shared `cluster_ca.key.json` private key.
//! - Every node holds ONLY its own `ML-DSA-65` + `ML-KEM-768` private keypair (`node_key.json`).
//! - Cluster governance is anchored by an append-only, monotonically versioned [`TrustChain`]
//!   (`Vec<SignedTrustRing>`). Every active [`AdminMember`] in the latest [`SignedTrustRing`] is
//!   an equal cluster peer that can independently:
//!   1. Issue single-use enrollment tickets (`anixjoin1_...`) and sign `NodeCert`s (for `admin`,
//!      `worker`, or `readonly` nodes), automatically advancing `TrustRing` epoch when adding an admin;
//!   2. Revoke any node (including a lost/compromised founding admin, removing it from `TrustRing`
//!      and publishing `SignedCrl` `rev + 1`, while refusing to remove the last remaining admin);
//!   3. Sign and distribute cluster-wide `SignedPolicy` ACL updates (`rev + 1`).
//! - Newly enrolled `admin` nodes immediately self-sign their own `NodeCert` once listed in
//!   `TrustRing`, so revoking the inviting admin never disrupts surviving admins.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::acl::{AclRule, VerifiedCaller};
use crate::crypto::{
    AuthError, KemKeypair, KemPublicKey, KeyAlg, SigningKeypair, SigningPublicKey, aead_open,
    aead_seal, b64_decode, b64_encode, ct_eq, hkdf_sha256, random_bytes, sha256, sha256_hex,
};

const DOMAIN_TRUST_RING: &[u8] = b"anix-trust-ring-v1";
const DOMAIN_CERT: &[u8] = b"anix-node-cert-v1";
const DOMAIN_CRL: &[u8] = b"anix-crl-v1";
const DOMAIN_POLICY: &[u8] = b"anix-policy-v1";
const DOMAIN_ENROLL_PROOF: &[u8] = b"anix-enroll-proof-v1";
const GENESIS_DOMAIN: &[u8] = b"anix-hive-genesis-v1\0";

/// Ticket string prefix (`anixjoin1_<base64url(json)>`).
pub const TICKET_PREFIX: &str = "anixjoin1_";
/// Default NodeCert validity window (365 days).
pub const DEFAULT_CERT_TTL_SECS: u64 = 365 * 24 * 3600;
/// Default EnrollmentTicket validity window (10 minutes).
pub const DEFAULT_TICKET_TTL_SECS: u64 = 600;
/// Clock skew tolerance when checking `issued_at` / `expires_at` (5 minutes).
const CLOCK_SKEW_SECS: u64 = 300;
const MAX_VERIFIER_CACHE_ENTRIES: usize = 512;

/// Current Unix timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn generate_cert_serial() -> u64 {
    let bytes = random_bytes::<8>();
    let v = u64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff;
    if v == 0 { 1 } else { v }
}

/// Built-in node authorization role stamped into every signed `NodeCert`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeRole {
    /// Full cluster control (peer-equal admin in TrustRing: invite, revoke, ACL policy, Workbench, all caps).
    Admin,
    /// Compute / Agent worker (`mesh:gossip`, `ping.*`, configured `cap:*`; no governance or Workbench takeover).
    Worker,
    /// Read-only observer (topology + read-only Workbench; no governance, no prompts, no `spawn.*`).
    Readonly,
}

impl NodeRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Worker => "worker",
            Self::Readonly => "readonly",
        }
    }

    pub fn parse(s: &str) -> Result<Self, AuthError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "admin" => Ok(Self::Admin),
            "worker" => Ok(Self::Worker),
            "readonly" | "read-only" | "read_only" => Ok(Self::Readonly),
            other => Err(AuthError::InvalidEncoding(format!(
                "unknown role `{other}` (expected admin, worker, or readonly)"
            ))),
        }
    }
}

// ─────────────────────────────── Leaderless Trust Ring ───────────────────────────────

/// A peer-equal cluster administrator listed in [`TrustRingPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminMember {
    pub node_id: String,
    pub sign_alg: KeyAlg,
    pub sign_pk_b64: String,
    /// Lowercase 64-char SHA-256 hex of `sign_pk` bytes.
    pub key_fp: String,
    pub added_at: u64,
}

impl AdminMember {
    pub fn from_signing_pk(
        node_id: impl Into<String>,
        pk: &SigningPublicKey,
        added_at: u64,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            sign_alg: KeyAlg::MlDsa65,
            sign_pk_b64: pk.to_b64(),
            key_fp: pk.fingerprint_hex().to_owned(),
            added_at,
        }
    }

    pub fn verifying_key(&self) -> Result<SigningPublicKey, AuthError> {
        if self.sign_alg != KeyAlg::MlDsa65 {
            return Err(AuthError::CertRejected(format!(
                "unsupported admin key alg `{}`",
                self.sign_alg.as_str()
            )));
        }
        let pk = SigningPublicKey::from_b64(&self.sign_pk_b64)?;
        if !ct_eq(
            pk.fingerprint_hex().as_bytes(),
            self.key_fp.to_ascii_lowercase().as_bytes(),
        ) {
            return Err(AuthError::CertRejected(format!(
                "admin `{}` public key does not match key_fp",
                self.node_id
            )));
        }
        Ok(pk)
    }
}

/// Signed payload of a monotonic Cluster Trust Ring snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustRingPayload {
    pub version: u8,
    pub cluster_id: String,
    /// Immutable 64-char lowercase hex genesis fingerprint identifying the cluster.
    pub cluster_fp: String,
    /// Strictly increasing epoch (`1` = genesis).
    pub epoch: u64,
    pub updated_at: u64,
    /// Active peer-equal administrators (always non-empty).
    pub admins: Vec<AdminMember>,
}

/// Admin-signed Cluster Trust Ring link (ML-DSA-65).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedTrustRing {
    pub payload: TrustRingPayload,
    /// Key fingerprint of the active admin who signed this epoch.
    pub issuer_key_fp: String,
    pub sig_b64: String,
}

impl SignedTrustRing {
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, AuthError> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("trust ring encode: {e}")))
    }

    pub fn find_admin(&self, key_fp: &str) -> Option<&AdminMember> {
        self.payload
            .admins
            .iter()
            .find(|a| a.key_fp.eq_ignore_ascii_case(key_fp))
    }

    pub fn has_admin_key(&self, key_fp: &str) -> bool {
        self.find_admin(key_fp).is_some()
    }

    pub fn has_admin_node(&self, node_id: &str) -> bool {
        self.payload
            .admins
            .iter()
            .any(|a| a.node_id.eq_ignore_ascii_case(node_id))
    }

    fn verify_self_consistency(&self) -> Result<(), AuthError> {
        if self.payload.version != 1 {
            return Err(AuthError::CertRejected(format!(
                "unsupported trust ring version {}",
                self.payload.version
            )));
        }
        if self.payload.cluster_fp.len() != 64 {
            return Err(AuthError::CertRejected(
                "invalid cluster_fp length in trust ring".into(),
            ));
        }
        if self.payload.admins.is_empty() {
            return Err(AuthError::CertRejected(
                "trust ring must contain at least one admin".into(),
            ));
        }
        let mut seen_fps = BTreeSet::new();
        for admin in &self.payload.admins {
            admin.verifying_key()?;
            if !seen_fps.insert(admin.key_fp.to_ascii_lowercase()) {
                return Err(AuthError::CertRejected(format!(
                    "duplicate admin key_fp `{}` in trust ring",
                    admin.key_fp
                )));
            }
        }
        Ok(())
    }

    /// Verify a genesis Trust Ring (`epoch == 1`), self-signed by the founding admin.
    pub fn verify_genesis(&self) -> Result<(), AuthError> {
        self.verify_self_consistency()?;
        if self.payload.epoch != 1 {
            return Err(AuthError::CertRejected(format!(
                "genesis trust ring must have epoch 1 (got {})",
                self.payload.epoch
            )));
        }
        let issuer = self.find_admin(&self.issuer_key_fp).ok_or_else(|| {
            AuthError::CertRejected("genesis trust ring issuer is not in admins list".into())
        })?;
        let vk = issuer.verifying_key()?;
        let bytes = self.canonical_payload_bytes()?;
        vk.verify_domain_b64(DOMAIN_TRUST_RING, &bytes, &self.sig_b64)
            .map_err(|_| AuthError::CertRejected("invalid genesis trust ring signature".into()))
    }

    /// Verify a transition from `prev` (`epoch E`) to `self` (`epoch > E`), signed by an active
    /// admin present in `prev.payload.admins`.
    pub fn verify_transition(&self, prev: &SignedTrustRing) -> Result<(), AuthError> {
        self.verify_self_consistency()?;
        if !ct_eq(
            self.payload.cluster_fp.as_bytes(),
            prev.payload.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CertRejected(
                "trust ring transition cluster_fp mismatch".into(),
            ));
        }
        if self.payload.epoch <= prev.payload.epoch {
            return Err(AuthError::CertRejected(format!(
                "non-monotonic trust ring epoch {} <= {}",
                self.payload.epoch, prev.payload.epoch
            )));
        }
        let issuer = prev.find_admin(&self.issuer_key_fp).ok_or_else(|| {
            AuthError::CertRejected(format!(
                "trust ring epoch {} signer `{}` is not an active admin in epoch {}",
                self.payload.epoch, self.issuer_key_fp, prev.payload.epoch
            ))
        })?;
        let vk = issuer.verifying_key()?;
        let bytes = self.canonical_payload_bytes()?;
        vk.verify_domain_b64(DOMAIN_TRUST_RING, &bytes, &self.sig_b64)
            .map_err(|_| {
                AuthError::CertRejected(format!(
                    "invalid trust ring signature at epoch {}",
                    self.payload.epoch
                ))
            })
    }

    fn sign(payload: TrustRingPayload, signer: &SigningKeypair) -> Result<Self, AuthError> {
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("trust ring encode: {e}")))?;
        let sig_b64 = signer.sign_domain_b64(DOMAIN_TRUST_RING, &bytes);
        Ok(Self {
            payload,
            issuer_key_fp: signer.public_key().fingerprint_hex().to_owned(),
            sig_b64,
        })
    }
}

/// Ordered, cryptographically linked history of [`SignedTrustRing`] transitions (`epoch 1..=latest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustChain {
    pub rings: Vec<SignedTrustRing>,
}

impl TrustChain {
    /// Create a brand-new genesis `TrustChain` (`epoch = 1`) founded by `founder_node_id`.
    pub fn generate_genesis(
        cluster_id: impl Into<String>,
        founder_node_id: impl Into<String>,
        founder_kp: &SigningKeypair,
    ) -> Result<Self, AuthError> {
        let cluster_id = cluster_id.into();
        let founder_node_id = founder_node_id.into();
        let now = now_unix_secs();
        let nonce = random_bytes::<32>();
        let mut gen_input = Vec::new();
        gen_input.extend_from_slice(GENESIS_DOMAIN);
        gen_input.extend_from_slice(cluster_id.as_bytes());
        gen_input.push(0);
        gen_input.extend_from_slice(&nonce);
        gen_input.extend_from_slice(founder_kp.public_key().fingerprint_hex().as_bytes());
        let cluster_fp = sha256_hex(&gen_input);

        let founder = AdminMember::from_signing_pk(founder_node_id, founder_kp.public_key(), now);
        let payload = TrustRingPayload {
            version: 1,
            cluster_id,
            cluster_fp,
            epoch: 1,
            updated_at: now,
            admins: vec![founder],
        };
        let genesis = SignedTrustRing::sign(payload, founder_kp)?;
        genesis.verify_genesis()?;
        Ok(Self {
            rings: vec![genesis],
        })
    }

    /// Validate the entire genesis-to-latest chain of trust.
    pub fn verify(&self) -> Result<(), AuthError> {
        let Some(first) = self.rings.first() else {
            return Err(AuthError::CertRejected("empty trust chain".into()));
        };
        first.verify_genesis()?;
        for win in self.rings.windows(2) {
            win[1].verify_transition(&win[0])?;
        }
        Ok(())
    }

    pub fn latest(&self) -> &SignedTrustRing {
        self.rings
            .last()
            .expect("TrustChain invariant: rings is always non-empty")
    }

    pub fn cluster_id(&self) -> &str {
        &self.latest().payload.cluster_id
    }

    pub fn cluster_fp(&self) -> &str {
        &self.latest().payload.cluster_fp
    }

    pub fn epoch(&self) -> u64 {
        self.latest().payload.epoch
    }

    /// Return all ring links strictly newer than `known_epoch` (ordered ascending).
    pub fn updates_since(&self, known_epoch: u64) -> Vec<SignedTrustRing> {
        self.rings
            .iter()
            .filter(|r| r.payload.epoch > known_epoch)
            .cloned()
            .collect()
    }

    /// Validate and append any monotonically newer ring transitions.
    ///
    /// Returns `Ok(true)` if the chain advanced to a strictly higher epoch.
    pub fn apply_updates(&mut self, updates: &[SignedTrustRing]) -> Result<bool, AuthError> {
        if updates.is_empty() {
            return Ok(false);
        }
        let mut sorted: Vec<SignedTrustRing> = updates.to_vec();
        sorted.sort_by_key(|r| r.payload.epoch);
        let start_epoch = self.epoch();
        for cand in sorted {
            if cand.payload.epoch <= self.epoch() {
                continue;
            }
            cand.verify_transition(self.latest())?;
            self.rings.push(cand);
        }
        Ok(self.epoch() > start_epoch)
    }
}

// ─────────────────────────────── Node Certificates, CRL, Policy ───────────────────────────────

/// Signed payload of a `NodeCert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCertPayload {
    pub version: u8,
    pub serial: u64,
    pub cluster_fp: String,
    pub node_id: String,
    pub role: NodeRole,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub sign_alg: KeyAlg,
    pub sign_pk_b64: String,
    pub kem_alg: KeyAlg,
    pub kem_pk_b64: String,
    pub issued_at: u64,
    pub expires_at: u64,
    /// Key fingerprint of the active admin who signed this certificate.
    pub issuer_key_fp: String,
}

/// Admin-signed Node Identity Certificate (ML-DSA-65).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCert {
    pub payload: NodeCertPayload,
    pub ca_sig_b64: String,
}

impl NodeCert {
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, AuthError> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("cert encode: {e}")))
    }

    pub fn cert_hash(&self) -> Result<[u8; 32], AuthError> {
        let raw = serde_json::to_vec(self)
            .map_err(|e| AuthError::InvalidEncoding(format!("cert hash encode: {e}")))?;
        Ok(sha256(&raw))
    }

    pub fn signing_public_key(&self) -> Result<SigningPublicKey, AuthError> {
        if self.payload.sign_alg != KeyAlg::MlDsa65 {
            return Err(AuthError::CertRejected(format!(
                "unsupported cert sign_alg `{}`",
                self.payload.sign_alg.as_str()
            )));
        }
        SigningPublicKey::from_b64(&self.payload.sign_pk_b64)
    }

    pub fn kem_public_key(&self) -> Result<KemPublicKey, AuthError> {
        if self.payload.kem_alg != KeyAlg::MlKem768 {
            return Err(AuthError::CertRejected(format!(
                "unsupported cert kem_alg `{}`",
                self.payload.kem_alg.as_str()
            )));
        }
        KemPublicKey::from_b64(&self.payload.kem_pk_b64)
    }

    pub fn key_fingerprint(&self) -> Result<String, AuthError> {
        Ok(self.signing_public_key()?.fingerprint_hex().to_owned())
    }

    /// Sign a `NodeCertPayload` with an active admin's `ML-DSA-65` private key.
    fn sign(mut payload: NodeCertPayload, signer: &SigningKeypair) -> Result<Self, AuthError> {
        payload.issuer_key_fp = signer.public_key().fingerprint_hex().to_owned();
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("cert encode: {e}")))?;
        let ca_sig_b64 = signer.sign_domain_b64(DOMAIN_CERT, &bytes);
        Ok(Self {
            payload,
            ca_sig_b64,
        })
    }
}

/// Signed payload of a monotonic Cluster Revocation List.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrlPayload {
    pub version: u8,
    pub cluster_fp: String,
    pub rev: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_nodes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_serials: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revoked_key_fps: Vec<String>,
}

/// Monotonic, admin-signed Revocation List gossiped across every handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCrl {
    pub payload: CrlPayload,
    pub issuer_key_fp: String,
    pub ca_sig_b64: String,
}

impl SignedCrl {
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, AuthError> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("crl encode: {e}")))
    }

    pub fn verify(&self, ring: &SignedTrustRing) -> Result<(), AuthError> {
        if self.payload.version != 1 {
            return Err(AuthError::CrlRejected(format!(
                "unsupported CRL version {}",
                self.payload.version
            )));
        }
        if !ct_eq(
            self.payload.cluster_fp.as_bytes(),
            ring.payload.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CrlRejected("CRL cluster_fp mismatch".into()));
        }
        let issuer = ring.find_admin(&self.issuer_key_fp).ok_or_else(|| {
            AuthError::CrlRejected(format!(
                "CRL signer `{}` is not an active admin in Trust Ring epoch {}",
                self.issuer_key_fp, ring.payload.epoch
            ))
        })?;
        let vk = issuer.verifying_key()?;
        let bytes = self.canonical_payload_bytes()?;
        vk.verify_domain_b64(DOMAIN_CRL, &bytes, &self.ca_sig_b64)
            .map_err(|_| AuthError::CrlRejected("invalid CRL admin signature".into()))
    }

    pub fn is_key_revoked(&self, key_fp: &str) -> bool {
        self.payload
            .revoked_key_fps
            .iter()
            .any(|fp| fp.eq_ignore_ascii_case(key_fp))
    }

    pub fn is_revoked(&self, cert: &NodeCert, key_fp: &str) -> bool {
        self.matches(&cert.payload.node_id, cert.payload.serial, key_fp)
    }

    fn matches(&self, node_id: &str, serial: u64, key_fp: &str) -> bool {
        self.payload.revoked_serials.contains(&serial)
            || self
                .payload
                .revoked_nodes
                .iter()
                .any(|n| n.eq_ignore_ascii_case(node_id))
            || self.is_key_revoked(key_fp)
    }

    pub fn revokes_caller(&self, caller: &VerifiedCaller) -> bool {
        match caller {
            VerifiedCaller::LocalAdmin => false,
            VerifiedCaller::RemoteNode {
                node_id,
                key_fp,
                cert_serial,
                ..
            } => self.matches(node_id, *cert_serial, key_fp),
        }
    }

    fn sign(payload: CrlPayload, signer: &SigningKeypair) -> Result<Self, AuthError> {
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("crl encode: {e}")))?;
        let ca_sig_b64 = signer.sign_domain_b64(DOMAIN_CRL, &bytes);
        Ok(Self {
            payload,
            issuer_key_fp: signer.public_key().fingerprint_hex().to_owned(),
            ca_sig_b64,
        })
    }
}

/// Signed payload of a monotonic cluster-wide ACL policy (`policy.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyPayload {
    pub version: u8,
    pub cluster_fp: String,
    pub rev: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AclRule>,
}

/// Monotonic, admin-signed cluster ACL policy gossiped across `APQT/1` handshakes and `POST /v1/policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedPolicy {
    pub payload: PolicyPayload,
    pub issuer_key_fp: String,
    pub ca_sig_b64: String,
}

impl SignedPolicy {
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, AuthError> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("policy encode: {e}")))
    }

    pub fn verify(&self, ring: &SignedTrustRing) -> Result<(), AuthError> {
        if self.payload.version != 1 {
            return Err(AuthError::CertRejected(format!(
                "unsupported policy version {}",
                self.payload.version
            )));
        }
        if !ct_eq(
            self.payload.cluster_fp.as_bytes(),
            ring.payload.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CertRejected("policy cluster_fp mismatch".into()));
        }
        let issuer = ring.find_admin(&self.issuer_key_fp).ok_or_else(|| {
            AuthError::CertRejected(format!(
                "policy signer `{}` is not an active admin in Trust Ring epoch {}",
                self.issuer_key_fp, ring.payload.epoch
            ))
        })?;
        let vk = issuer.verifying_key()?;
        let bytes = self.canonical_payload_bytes()?;
        vk.verify_domain_b64(DOMAIN_POLICY, &bytes, &self.ca_sig_b64)
            .map_err(|_| AuthError::CertRejected("invalid policy admin signature".into()))
    }

    fn sign(payload: PolicyPayload, signer: &SigningKeypair) -> Result<Self, AuthError> {
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("policy encode: {e}")))?;
        let ca_sig_b64 = signer.sign_domain_b64(DOMAIN_POLICY, &bytes);
        Ok(Self {
            payload,
            issuer_key_fp: signer.public_key().fingerprint_hex().to_owned(),
            ca_sig_b64,
        })
    }
}

// ─────────────────────────────── Compact PQ Enrollment Tickets ───────────────────────────────

/// Compact, Post-Quantum MITM-pinned Enrollment Ticket payload.
///
/// Supports both direct `seed_addr` (`host:port`) AND Blind-E2E Relay enrollment (`relay_url` +
/// `issuer_node_id`) when the inviting admin is behind NAT.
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

impl EnrollmentTicket {
    pub fn encode_token(&self) -> Result<String, AuthError> {
        let json = serde_json::to_vec(self)
            .map_err(|e| AuthError::InvalidEncoding(format!("ticket serialize: {e}")))?;
        Ok(format!("{TICKET_PREFIX}{}", b64_encode(&json)))
    }

    pub fn decode_token(s: &str) -> Result<Self, AuthError> {
        let raw = s.trim();
        let b64 = raw.strip_prefix(TICKET_PREFIX).ok_or_else(|| {
            AuthError::TicketRejected(format!("ticket must start with `{TICKET_PREFIX}`"))
        })?;
        let json = b64_decode(b64)?;
        serde_json::from_slice(&json)
            .map_err(|e| AuthError::TicketRejected(format!("malformed ticket JSON: {e}")))
    }

    pub fn is_ticket_string(s: &str) -> bool {
        s.trim().starts_with(TICKET_PREFIX)
    }

    fn secret_bytes(&self) -> Result<[u8; 32], AuthError> {
        let raw = b64_decode(&self.payload.secret_b64)?;
        raw.try_into()
            .map_err(|_| AuthError::TicketRejected("invalid ticket secret length".into()))
    }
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
struct EnrollPlaintext {
    node_id: String,
    sign_pk_b64: String,
    kem_pk_b64: String,
    /// Proof-of-possession signature by joining node's ML-DSA-65 private key over
    /// `ticket_id || node_id || kem_pk_b64`.
    pop_sig_b64: String,
}

/// Encrypted enrollment response returned by `POST /v1/enroll` (or Relay enroll).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub version: u8,
    pub kem_ct_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Decrypted enrollment bundle received by a newly joined node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrolledBundle {
    pub trust_chain: TrustChain,
    pub node_cert: NodeCert,
    pub crl: SignedCrl,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<SignedPolicy>,
}

fn enroll_pop_message(ticket_id: &str, node_id: &str, kem_pk_b64: &str) -> Vec<u8> {
    format!("{ticket_id}\n{node_id}\n{kem_pk_b64}").into_bytes()
}

/// Build an encrypted `EnrollRequest` for a joining node using the compact ticket's 256-bit secret.
pub fn build_enroll_request(
    ticket: &EnrollmentTicket,
    node_id: &str,
    identity: &NodeIdentity,
) -> Result<EnrollRequest, AuthError> {
    let mut ticket_sec = ticket.secret_bytes()?;
    let kem_pk_b64 = identity.kem.public_key().to_b64();
    let pop_msg = enroll_pop_message(&ticket.payload.ticket_id, node_id, &kem_pk_b64);
    let pop_sig_b64 = identity
        .signing
        .sign_domain_b64(DOMAIN_ENROLL_PROOF, &pop_msg);

    let plain = EnrollPlaintext {
        node_id: node_id.to_owned(),
        sign_pk_b64: identity.signing.public_key().to_b64(),
        kem_pk_b64: kem_pk_b64.clone(),
        pop_sig_b64,
    };
    let plain_bytes = serde_json::to_vec(&plain)
        .map_err(|e| AuthError::InvalidEncoding(format!("enroll encode: {e}")))?;

    let mut key = [0u8; 32];
    hkdf_sha256(
        &ticket_sec,
        ticket.payload.ticket_id.as_bytes(),
        b"anix-enroll-req-v1",
        &mut key,
    )?;
    ticket_sec.zeroize();
    let nonce = random_bytes::<12>();
    let ct = aead_seal(
        &key,
        &nonce,
        ticket.payload.ticket_id.as_bytes(),
        &plain_bytes,
    )?;
    key.zeroize();

    Ok(EnrollRequest {
        version: 1,
        ticket_id: ticket.payload.ticket_id.clone(),
        nonce_b64: b64_encode(&nonce),
        ciphertext_b64: b64_encode(&ct),
        client_kem_pk_b64: kem_pk_b64,
    })
}

/// Decrypt and verify an `EnrollResponse` using the joining node's `ML-KEM-768` keypair and pinned `ticket`.
///
/// If the joining node was enrolled as `NodeRole::Admin`, it verifies its own public key is active
/// in the returned `TrustChain` and immediately **self-signs** its `NodeCert` so future revocation
/// of the inviting admin can never invalidate this surviving admin.
pub fn open_enroll_response(
    resp: &EnrollResponse,
    identity: &NodeIdentity,
    ticket: &EnrollmentTicket,
) -> Result<EnrolledBundle, AuthError> {
    if resp.version != 1 {
        return Err(AuthError::Handshake(format!(
            "unsupported enroll response version {}",
            resp.version
        )));
    }
    let mut ticket_sec = ticket.secret_bytes()?;
    let kem_ct = b64_decode(&resp.kem_ct_b64)?;
    let nonce_vec = b64_decode(&resp.nonce_b64)?;
    let nonce: [u8; 12] = nonce_vec
        .try_into()
        .map_err(|_| AuthError::InvalidEncoding("invalid enroll response nonce".into()))?;
    let ciphertext = b64_decode(&resp.ciphertext_b64)?;

    let mut ss = identity.kem.decapsulate(&kem_ct)?;
    let mut combined = [0u8; 64];
    combined[..32].copy_from_slice(&ss);
    combined[32..].copy_from_slice(&ticket_sec);
    ss.zeroize();
    ticket_sec.zeroize();

    let mut key = [0u8; 32];
    hkdf_sha256(&combined, &kem_ct, b"anix-enroll-resp-v1", &mut key)?;
    combined.zeroize();
    let plain_bytes = aead_open(&key, &nonce, b"anix-enroll-resp-v1", &ciphertext)?;
    key.zeroize();

    let mut bundle: EnrolledBundle = serde_json::from_slice(&plain_bytes)
        .map_err(|e| AuthError::CertRejected(format!("malformed enrolled bundle: {e}")))?;

    // CRITICAL anti-MITM check: verify returned TrustChain matches pinned ticket.cluster_fp!
    bundle.trust_chain.verify()?;
    if !ct_eq(
        bundle.trust_chain.cluster_fp().as_bytes(),
        ticket.payload.cluster_fp.as_bytes(),
    ) {
        return Err(AuthError::CertRejected(
            "MITM detected: returned cluster_fp does not match pinned ticket cluster_fp".into(),
        ));
    }

    let verifier = CertVerifier::new(bundle.trust_chain.clone(), bundle.crl.clone())?;
    if let Some(ref pol) = bundle.policy {
        pol.verify(bundle.trust_chain.latest())?;
    }
    let _caller = verifier.verify_cert(&bundle.node_cert, now_unix_secs())?;

    // Confirm cert actually binds our own public keys.
    if bundle.node_cert.payload.sign_pk_b64 != identity.signing.public_key().to_b64()
        || bundle.node_cert.payload.kem_pk_b64 != identity.kem.public_key().to_b64()
    {
        return Err(AuthError::CertRejected(
            "returned NodeCert public keys do not match local node identity".into(),
        ));
    }

    // Peer-equal Admin independence: self-sign our own NodeCert once admitted to TrustRing so
    // revoking the inviter later never disrupts this admin!
    if bundle.node_cert.payload.role == NodeRole::Admin {
        let my_fp = identity.signing.public_key().fingerprint_hex();
        if !bundle.trust_chain.latest().has_admin_key(my_fp) {
            return Err(AuthError::CertRejected(
                "admin enrollment missing local public key in cluster Trust Ring".into(),
            ));
        }
        let self_signed = NodeCert::sign(bundle.node_cert.payload.clone(), &identity.signing)?;
        verifier.verify_cert(&self_signed, now_unix_secs())?;
        bundle.node_cert = self_signed;
    }

    Ok(bundle)
}

// ─────────────────────────────── Peer-Equal Admin Authority & Ledger ───────────────────────────────

/// Audit record of a certificate issued by this admin node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedCertRecord {
    pub serial: u64,
    pub node_id: String,
    pub role: NodeRole,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub key_fp: String,
    pub issued_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TicketUsageRecord {
    ticket_id: String,
    secret_b64: String,
    role: NodeRole,
    tags: Vec<String>,
    max_uses: u32,
    used: u32,
    expires_at: u64,
}

/// Local operational ledger stored on each admin node (`admin_ledger.json`, `0600`).
/// Contains ONLY locally generated single-use ticket secrets and audit records — ZERO shared CA keys.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminLedger {
    #[serde(default = "default_ledger_version")]
    version: u8,
    #[serde(default)]
    issued: Vec<IssuedCertRecord>,
    #[serde(default)]
    tickets: BTreeMap<String, TicketUsageRecord>,
}

fn default_ledger_version() -> u8 {
    1
}

/// Result of processing an `EnrollRequest` on an admin node.
#[derive(Debug)]
pub struct EnrollOutcome {
    pub response: EnrollResponse,
    pub cert: NodeCert,
    /// Present when enrolling a new `Admin` advanced the Cluster Trust Ring epoch.
    pub new_ring: Option<SignedTrustRing>,
}

/// Result of revoking a node on an admin node.
#[derive(Debug)]
pub struct RevokeOutcome {
    pub crl: SignedCrl,
    /// Present when the revoked node was an `Admin` removed from the Cluster Trust Ring.
    pub new_ring: Option<SignedTrustRing>,
}

/// Leaderless peer-equal Admin authority available on EVERY active `role = admin` node.
///
/// Uses ONLY the local node's own `ML-DSA-65` private key (`NodeIdentity.signing`) and shares
/// live cluster state (`TrustChain`, `SignedCrl`, `SignedPolicy`) through [`CertVerifier`].
#[derive(Debug)]
pub struct AdminAuthority {
    node_id: String,
    identity: Arc<NodeIdentity>,
    verifier: Arc<CertVerifier>,
    ledger: AdminLedger,
}

impl AdminAuthority {
    pub fn new(
        node_id: impl Into<String>,
        identity: Arc<NodeIdentity>,
        verifier: Arc<CertVerifier>,
        ledger: AdminLedger,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            identity,
            verifier,
            ledger,
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn my_key_fp(&self) -> &str {
        self.identity.signing.public_key().fingerprint_hex()
    }

    pub fn is_active_admin(&self) -> bool {
        let fp = self.my_key_fp();
        self.verifier.current_ring().has_admin_key(fp)
            && !self.verifier.current_crl().is_key_revoked(fp)
    }

    fn ensure_active_admin(&self) -> Result<(), AuthError> {
        if !self.is_active_admin() {
            return Err(AuthError::CertRejected(format!(
                "local node `{}` is no longer an active admin in Trust Ring epoch {}",
                self.node_id,
                self.verifier.ring_epoch()
            )));
        }
        Ok(())
    }

    pub fn cluster_id(&self) -> String {
        self.verifier.cluster_id()
    }

    pub fn cluster_fp(&self) -> String {
        self.verifier.cluster_fp()
    }

    pub fn verifier(&self) -> &Arc<CertVerifier> {
        &self.verifier
    }

    pub fn trust_chain(&self) -> TrustChain {
        self.verifier.trust_chain()
    }

    pub fn crl(&self) -> SignedCrl {
        self.verifier.current_crl()
    }

    pub fn policy(&self) -> Option<SignedPolicy> {
        self.verifier.current_policy()
    }

    pub fn ledger(&self) -> &AdminLedger {
        &self.ledger
    }

    pub fn issued_certs(&self) -> &[IssuedCertRecord] {
        &self.ledger.issued
    }

    /// Sign a new monotonic cluster-wide ACL policy revision with this admin's `ML-DSA-65` key.
    pub fn sign_policy(&mut self, rules: Vec<AclRule>) -> Result<SignedPolicy, AuthError> {
        self.ensure_active_admin()?;
        let next_rev = self.verifier.policy_rev().saturating_add(1);
        let payload = PolicyPayload {
            version: 1,
            cluster_fp: self.cluster_fp(),
            rev: next_rev,
            updated_at: now_unix_secs(),
            rules,
        };
        let signed = SignedPolicy::sign(payload, &self.identity.signing)?;
        self.verifier.update_policy(signed.clone())?;
        Ok(signed)
    }

    /// Issue a signed `NodeCert` for a node's public keys.
    ///
    /// If `role == NodeRole::Admin` and the node's `sign_pk` is not yet in the active `TrustRing`,
    /// automatically advances `TrustRing` to `epoch + 1` adding the new admin.
    pub fn issue_node_cert(
        &mut self,
        node_id: impl Into<String>,
        role: NodeRole,
        tags: Vec<String>,
        sign_pk: &SigningPublicKey,
        kem_pk: &KemPublicKey,
        ttl_secs: u64,
    ) -> Result<(NodeCert, Option<SignedTrustRing>), AuthError> {
        self.ensure_active_admin()?;
        let now = now_unix_secs();
        let node_id = node_id.into();
        let key_fp = sign_pk.fingerprint_hex().to_owned();

        // When admitting a new Admin, advance TrustRing FIRST so the new admin is active.
        let mut new_ring = None;
        if role == NodeRole::Admin && !self.verifier.current_ring().has_admin_key(&key_fp) {
            let cur = self.verifier.current_ring();
            let mut admins = cur.payload.admins.clone();
            admins.push(AdminMember::from_signing_pk(node_id.clone(), sign_pk, now));
            let next_payload = TrustRingPayload {
                version: 1,
                cluster_id: cur.payload.cluster_id.clone(),
                cluster_fp: cur.payload.cluster_fp.clone(),
                epoch: cur.payload.epoch.saturating_add(1),
                updated_at: now,
                admins,
            };
            let signed_ring = SignedTrustRing::sign(next_payload, &self.identity.signing)?;
            self.verifier
                .update_trust_ring(std::slice::from_ref(&signed_ring))?;
            new_ring = Some(signed_ring);
        }

        let serial = generate_cert_serial();
        let payload = NodeCertPayload {
            version: 1,
            serial,
            cluster_fp: self.cluster_fp(),
            node_id: node_id.clone(),
            role,
            tags: tags.clone(),
            sign_alg: KeyAlg::MlDsa65,
            sign_pk_b64: sign_pk.to_b64(),
            kem_alg: KeyAlg::MlKem768,
            kem_pk_b64: kem_pk.to_b64(),
            issued_at: now,
            expires_at: now.saturating_add(ttl_secs.max(60)),
            issuer_key_fp: self.my_key_fp().to_owned(),
        };
        let cert = NodeCert::sign(payload, &self.identity.signing)?;

        self.ledger.issued.push(IssuedCertRecord {
            serial,
            node_id,
            role,
            tags,
            key_fp,
            issued_at: now,
            expires_at: cert.payload.expires_at,
            revoked: false,
        });

        Ok((cert, new_ring))
    }

    /// Issue a compact bounded-use, short-lived `EnrollmentTicket` carrying a 256-bit PQ one-time
    /// secret and pinning `cluster_fp`, with optional public Relay fallback for NAT traversal.
    pub fn issue_ticket(
        &mut self,
        seed_addr: impl Into<String>,
        relay_url: Option<String>,
        role: NodeRole,
        tags: Vec<String>,
        ttl_secs: u64,
        max_uses: u32,
    ) -> Result<EnrollmentTicket, AuthError> {
        self.ensure_active_admin()?;
        let now = now_unix_secs();
        let id_bytes = random_bytes::<8>();
        let ticket_id = format!("tkt_{}", crate::crypto::hex_encode(&id_bytes));
        let mut secret = random_bytes::<32>();
        let secret_b64 = b64_encode(&secret);
        secret.zeroize();
        let max_uses = max_uses.max(1);
        let expires_at = now.saturating_add(ttl_secs.max(30));

        let clean_relay = relay_url.filter(|r| !r.trim().is_empty());
        let issuer_node_id = clean_relay.as_ref().map(|_| self.node_id.clone());

        let payload = TicketPayload {
            version: 1,
            ticket_id: ticket_id.clone(),
            seed_addr: seed_addr.into(),
            relay_url: clean_relay,
            issuer_node_id,
            cluster_fp: self.cluster_fp(),
            secret_b64: secret_b64.clone(),
            expires_at,
        };

        self.ledger.tickets.insert(
            ticket_id.clone(),
            TicketUsageRecord {
                ticket_id,
                secret_b64,
                role,
                tags,
                max_uses,
                used: 0,
                expires_at,
            },
        );
        self.ledger
            .tickets
            .retain(|_, rec| rec.expires_at + CLOCK_SKEW_SECS >= now);

        Ok(EnrollmentTicket { payload })
    }

    /// Process an encrypted `EnrollRequest` on this admin node, burn one ticket use, optionally
    /// advance `TrustRing` (for `role = admin`), issue `NodeCert`, and return the encrypted response.
    pub fn process_enroll_request(
        &mut self,
        req: &EnrollRequest,
    ) -> Result<EnrollOutcome, AuthError> {
        self.ensure_active_admin()?;
        if req.version != 1 {
            return Err(AuthError::TicketRejected(format!(
                "unsupported enroll request version {}",
                req.version
            )));
        }

        // 1. Lookup ticket in local admin ledger & check expiry + remaining uses.
        let now = now_unix_secs();
        let (mut ticket_sec, role, tags) = {
            let rec = self.ledger.tickets.get(&req.ticket_id).ok_or_else(|| {
                AuthError::TicketRejected("unknown or already pruned enrollment ticket".into())
            })?;
            if now > rec.expires_at.saturating_add(CLOCK_SKEW_SECS) {
                return Err(AuthError::TicketRejected(
                    "enrollment ticket expired".into(),
                ));
            }
            if rec.used >= rec.max_uses {
                return Err(AuthError::TicketRejected(
                    "enrollment ticket already exhausted".into(),
                ));
            }
            let sec_vec = b64_decode(&rec.secret_b64)?;
            let sec: [u8; 32] = sec_vec
                .try_into()
                .map_err(|_| AuthError::TicketRejected("corrupt ticket secret".into()))?;
            (sec, rec.role, rec.tags.clone())
        };

        // 2. Decrypt & authenticate EnrollRequest using the 256-bit one-time ticket secret.
        let nonce_vec = b64_decode(&req.nonce_b64)?;
        let nonce: [u8; 12] = nonce_vec
            .try_into()
            .map_err(|_| AuthError::InvalidEncoding("invalid enroll nonce".into()))?;
        let ciphertext = b64_decode(&req.ciphertext_b64)?;

        let mut req_key = [0u8; 32];
        hkdf_sha256(
            &ticket_sec,
            req.ticket_id.as_bytes(),
            b"anix-enroll-req-v1",
            &mut req_key,
        )?;
        let plain_bytes = aead_open(&req_key, &nonce, req.ticket_id.as_bytes(), &ciphertext)
            .map_err(|_| {
                ticket_sec.zeroize();
                req_key.zeroize();
                AuthError::TicketRejected("invalid enrollment ticket secret".into())
            })?;
        req_key.zeroize();

        let plain: EnrollPlaintext = serde_json::from_slice(&plain_bytes).map_err(|e| {
            ticket_sec.zeroize();
            AuthError::TicketRejected(format!("bad enroll payload: {e}"))
        })?;

        // 3. Validate joining node keys & ML-DSA-65 proof-of-possession signature.
        let clean_node_id = plain.node_id.trim();
        if clean_node_id.is_empty() || clean_node_id.len() > 128 {
            ticket_sec.zeroize();
            return Err(AuthError::TicketRejected("invalid node_id".into()));
        }
        let sign_pk = SigningPublicKey::from_b64(&plain.sign_pk_b64)?;
        let kem_pk = KemPublicKey::from_b64(&plain.kem_pk_b64)?;
        if plain.kem_pk_b64 != req.client_kem_pk_b64 {
            ticket_sec.zeroize();
            return Err(AuthError::TicketRejected(
                "client_kem_pk mismatch between outer envelope and inner payload".into(),
            ));
        }
        let pop_msg = enroll_pop_message(&req.ticket_id, clean_node_id, &plain.kem_pk_b64);
        sign_pk
            .verify_domain_b64(DOMAIN_ENROLL_PROOF, &pop_msg, &plain.pop_sig_b64)
            .map_err(|_| {
                ticket_sec.zeroize();
                AuthError::TicketRejected("node key proof-of-possession failed".into())
            })?;

        // 4. Burn one ticket use, optionally add new admin to TrustRing, and issue NodeCert.
        if let Some(rec) = self.ledger.tickets.get_mut(&req.ticket_id) {
            rec.used += 1;
        }
        let (cert, new_ring) = self.issue_node_cert(
            clean_node_id.to_owned(),
            role,
            tags,
            &sign_pk,
            &kem_pk,
            DEFAULT_CERT_TTL_SECS,
        )?;

        // 5. Encrypt EnrolledBundle back using hybrid ML-KEM-768 + ticket secret.
        let bundle = EnrolledBundle {
            trust_chain: self.trust_chain(),
            node_cert: cert.clone(),
            crl: self.crl(),
            policy: self.policy(),
        };
        let bundle_bytes = serde_json::to_vec(&bundle)
            .map_err(|e| AuthError::InvalidEncoding(format!("bundle encode: {e}")))?;
        let (resp_ct, mut resp_ss) = kem_pk.encapsulate();
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&resp_ss);
        combined[32..].copy_from_slice(&ticket_sec);
        resp_ss.zeroize();
        ticket_sec.zeroize();

        let mut resp_key = [0u8; 32];
        hkdf_sha256(&combined, &resp_ct, b"anix-enroll-resp-v1", &mut resp_key)?;
        combined.zeroize();
        let resp_nonce = random_bytes::<12>();
        let resp_ciphertext = aead_seal(
            &resp_key,
            &resp_nonce,
            b"anix-enroll-resp-v1",
            &bundle_bytes,
        )?;
        resp_key.zeroize();

        Ok(EnrollOutcome {
            response: EnrollResponse {
                version: 1,
                kem_ct_b64: b64_encode(&resp_ct),
                nonce_b64: b64_encode(&resp_nonce),
                ciphertext_b64: b64_encode(&resp_ciphertext),
            },
            cert,
            new_ring,
        })
    }

    /// Revoke a node by `node_id`.
    ///
    /// If the target is currently an active `Admin` in `TrustRing`, removes it in `epoch + 1`
    /// (refusing to remove the last remaining admin or self-lockout when no other admin remains)
    /// AND publishes a monotonic `SignedCrl` (`rev + 1`) signed by this surviving admin.
    pub fn revoke_node(&mut self, node_id: &str) -> Result<RevokeOutcome, AuthError> {
        self.ensure_active_admin()?;
        let cur_ring = self.verifier.current_ring();
        let cur_crl = self.verifier.current_crl();
        let mut nodes: BTreeSet<String> = cur_crl.payload.revoked_nodes.iter().cloned().collect();
        let mut serials: BTreeSet<u64> = cur_crl.payload.revoked_serials.iter().copied().collect();
        let mut key_fps: BTreeSet<String> =
            cur_crl.payload.revoked_key_fps.iter().cloned().collect();

        // If target is in TrustRing, remove it (with anti-lockout guard).
        let mut new_ring = None;
        let matching_admins: Vec<&AdminMember> = cur_ring
            .payload
            .admins
            .iter()
            .filter(|a| a.node_id.eq_ignore_ascii_case(node_id))
            .collect();
        if !matching_admins.is_empty() {
            let remaining: Vec<AdminMember> = cur_ring
                .payload
                .admins
                .iter()
                .filter(|a| !a.node_id.eq_ignore_ascii_case(node_id))
                .cloned()
                .collect();
            if remaining.is_empty() {
                return Err(AuthError::CertRejected(format!(
                    "cannot revoke `{node_id}`: it is the last remaining admin in the Trust Ring"
                )));
            }
            if !remaining
                .iter()
                .any(|a| a.key_fp.eq_ignore_ascii_case(self.my_key_fp()))
            {
                return Err(AuthError::CertRejected(format!(
                    "cannot self-revoke `{node_id}` from itself; run `hive auth revoke {node_id}` on another admin node"
                )));
            }
            for removed in &matching_admins {
                key_fps.insert(removed.key_fp.clone());
            }
            let next_payload = TrustRingPayload {
                version: 1,
                cluster_id: cur_ring.payload.cluster_id.clone(),
                cluster_fp: cur_ring.payload.cluster_fp.clone(),
                epoch: cur_ring.payload.epoch.saturating_add(1),
                updated_at: now_unix_secs(),
                admins: remaining,
            };
            let signed_ring = SignedTrustRing::sign(next_payload, &self.identity.signing)?;
            self.verifier
                .update_trust_ring(std::slice::from_ref(&signed_ring))?;
            new_ring = Some(signed_ring);
        }

        nodes.insert(node_id.to_owned());
        for rec in &mut self.ledger.issued {
            if rec.node_id.eq_ignore_ascii_case(node_id) {
                rec.revoked = true;
                serials.insert(rec.serial);
                key_fps.insert(rec.key_fp.clone());
            }
        }

        let next_payload = CrlPayload {
            version: 1,
            cluster_fp: self.cluster_fp(),
            rev: cur_crl.payload.rev.saturating_add(1),
            updated_at: now_unix_secs(),
            revoked_nodes: nodes.into_iter().collect(),
            revoked_serials: serials.into_iter().collect(),
            revoked_key_fps: key_fps.into_iter().collect(),
        };
        let crl = SignedCrl::sign(next_payload, &self.identity.signing)?;
        self.verifier.update_crl(crl.clone())?;
        Ok(RevokeOutcome { crl, new_ring })
    }
}

// ─────────────────────────────── Caching Cert Verifier ───────────────────────────────

#[derive(Debug, Clone)]
struct CachedCertEntry {
    caller: VerifiedCaller,
    expires_at: u64,
    sign_pk: SigningPublicKey,
    kem_pk: KemPublicKey,
}

/// Verified certificate & key bundle returned by [`CertVerifier`].
#[derive(Debug, Clone)]
pub struct VerifiedCert {
    pub caller: VerifiedCaller,
    pub sign_pk: SigningPublicKey,
    pub kem_pk: KemPublicKey,
}

type CertCacheKey = ([u8; 32], u64, u64);

type CrlCallback = Box<dyn Fn(&SignedCrl) + Send + Sync>;

/// Thread-safe Leaderless Multi-Admin certificate verifier with `(cert_hash, crl_rev, ring_epoch)` cache.
pub struct CertVerifier {
    crl_callback: Mutex<Option<CrlCallback>>,
    chain: RwLock<TrustChain>,
    crl: RwLock<SignedCrl>,
    crl_gen: AtomicUsize,
    policy: RwLock<Option<SignedPolicy>>,
    cache: RwLock<HashMap<CertCacheKey, CachedCertEntry>>,
    /// Maps verified `(node_id, cert_serial)` -> `issuer_key_fp` so `caller_revoked` also enforces
    /// issuer-admin revocation even when only a `VerifiedCaller` is available (e.g. queued envelopes).
    verified_issuers: RwLock<HashMap<(String, u64), String>>,
}

impl std::fmt::Debug for CertVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertVerifier")
            .field("cluster_fp", &self.cluster_fp())
            .field("crl_rev", &self.crl_rev())
            .finish_non_exhaustive()
    }
}

impl CertVerifier {
    /// Observe every accepted revision, including locally signed revocations.
    /// The callback may read the verifier but must not recursively update it.
    pub fn with_crl_callback(
        mut self,
        callback: impl Fn(&SignedCrl) + Send + Sync + 'static,
    ) -> Self {
        self.crl_callback = Mutex::new(Some(Box::new(callback)));
        self
    }

    pub fn caller_revoked(&self, caller: &VerifiedCaller) -> bool {
        let Ok(crl) = self.crl.read() else {
            return true;
        };
        if crl.revokes_caller(caller) {
            return true;
        }
        if let VerifiedCaller::RemoteNode {
            node_id,
            cert_serial,
            ..
        } = caller
        {
            let Ok(issuers) = self.verified_issuers.read() else {
                return true;
            };
            if let Some(issuer_fp) = issuers.get(&(node_id.clone(), *cert_serial))
                && crl.is_key_revoked(issuer_fp)
            {
                return true;
            }
        }
        false
    }

    /// Lock-free generation counter bumped on every accepted CRL update (32-bit target safe).
    pub fn crl_generation(&self) -> usize {
        self.crl_gen.load(Ordering::Acquire)
    }

    /// Returns `true` if the internal CRL lock has been poisoned (callers must fail closed).
    pub fn is_crl_poisoned(&self) -> bool {
        self.crl.is_poisoned()
    }

    /// Check an authenticated session without cloning the CRL or redoing the handshake.
    pub fn session_revoked(&self, caller: &VerifiedCaller, issuer: &str) -> bool {
        let Ok(crl) = self.crl.read() else {
            return true;
        };
        crl.revokes_caller(caller) || crl.is_key_revoked(issuer)
    }

    pub fn new(chain: TrustChain, crl: SignedCrl) -> Result<Self, AuthError> {
        chain.verify()?;
        crl.verify(chain.latest())?;
        Ok(Self {
            chain: RwLock::new(chain),
            crl_callback: Mutex::new(None),
            crl: RwLock::new(crl),
            crl_gen: AtomicUsize::new(1),
            policy: RwLock::new(None),
            cache: RwLock::new(HashMap::new()),
            verified_issuers: RwLock::new(HashMap::new()),
        })
    }

    pub fn cluster_id(&self) -> String {
        self.chain
            .read()
            .expect("chain lock")
            .cluster_id()
            .to_owned()
    }

    pub fn cluster_fp(&self) -> String {
        self.chain
            .read()
            .expect("chain lock")
            .cluster_fp()
            .to_owned()
    }

    pub fn ring_epoch(&self) -> u64 {
        self.chain.read().expect("chain lock").epoch()
    }

    pub fn current_ring(&self) -> SignedTrustRing {
        self.chain.read().expect("chain lock").latest().clone()
    }

    pub fn trust_chain(&self) -> TrustChain {
        self.chain.read().expect("chain lock").clone()
    }

    pub fn ring_updates_since(&self, known_epoch: u64) -> Vec<SignedTrustRing> {
        self.chain
            .read()
            .expect("chain lock")
            .updates_since(known_epoch)
    }

    /// Merge monotonically newer `SignedTrustRing` transitions received from handshake or `POST /v1/trust`.
    ///
    /// Returns `Ok(true)` if the local `TrustChain` advanced to a strictly higher epoch.
    pub fn update_trust_ring(&self, updates: &[SignedTrustRing]) -> Result<bool, AuthError> {
        if updates.is_empty() {
            return Ok(false);
        }
        let mut guard = self.chain.write().expect("chain lock");
        let advanced = guard.apply_updates(updates)?;
        drop(guard);
        if advanced && let Ok(mut cache) = self.cache.write() {
            cache.clear();
        }
        Ok(advanced)
    }

    pub fn current_policy(&self) -> Option<SignedPolicy> {
        self.policy.read().expect("policy lock").clone()
    }

    pub fn policy_rev(&self) -> u64 {
        self.policy
            .read()
            .expect("policy lock")
            .as_ref()
            .map(|p| p.payload.rev)
            .unwrap_or(0)
    }

    /// Merge a newer admin-signed `SignedPolicy` received from handshake or `POST /v1/policy`.
    pub fn update_policy(&self, candidate: SignedPolicy) -> Result<bool, AuthError> {
        let ring = self.current_ring();
        candidate.verify(&ring)?;
        let mut guard = self.policy.write().expect("policy lock");
        let cur_rev = guard.as_ref().map(|p| p.payload.rev).unwrap_or(0);
        if candidate.payload.rev <= cur_rev {
            return Ok(false);
        }
        *guard = Some(candidate);
        Ok(true)
    }

    pub fn current_crl(&self) -> SignedCrl {
        self.crl
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn crl_rev(&self) -> u64 {
        self.crl
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .payload
            .rev
    }

    /// Merge a newer admin-signed `SignedCrl` received from a peer handshake or gossip.
    pub fn update_crl(&self, candidate: SignedCrl) -> Result<bool, AuthError> {
        let ring = self.current_ring();
        candidate.verify(&ring)?;
        // Serialize publication and cleanup. Never hold the CRL write lock while
        // acquiring a session or connection pool lock (their read paths consult us).
        let callback = self
            .crl_callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut guard = self
            .crl
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if candidate.payload.rev <= guard.payload.rev {
            return Ok(false);
        }
        *guard = candidate.clone();
        self.crl_gen.fetch_add(1, Ordering::Release);
        self.crl.clear_poison();
        drop(guard);
        if let Ok(mut cache) = self.cache.write() {
            cache.clear();
        }
        if let Some(cb) = callback.as_ref()
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(&candidate))).is_err()
        {
            eprintln!(
                "Hive CRL cleanup panicked after publishing revision {}",
                candidate.payload.rev
            );
        }
        Ok(true)
    }

    /// Verify a `NodeCert` against the active Cluster Trust Ring, expiry window, and live CRL.
    pub fn verify_cert(&self, cert: &NodeCert, now: u64) -> Result<VerifiedCert, AuthError> {
        let cert_hash = cert.cert_hash()?;
        let ring = self.current_ring();
        let ring_epoch = ring.payload.epoch;
        let crl = self
            .crl
            .read()
            .map_err(|_| AuthError::CertRejected("revocation state unavailable".into()))?
            .clone();
        let crl_rev = crl.payload.rev;

        // Fast path: cache hit on `(cert_hash, crl_rev, ring_epoch)` (zero ML-DSA verify!).
        if let Ok(cache) = self.cache.read()
            && let Some(entry) = cache.get(&(cert_hash, crl_rev, ring_epoch))
            && now <= entry.expires_at.saturating_add(CLOCK_SKEW_SECS)
        {
            return Ok(VerifiedCert {
                caller: entry.caller.clone(),
                sign_pk: entry.sign_pk.clone(),
                kem_pk: entry.kem_pk.clone(),
            });
        }

        // Slow path: full ML-DSA-65 admin signature verification against active TrustRing.
        if cert.payload.version != 1 {
            return Err(AuthError::CertRejected(format!(
                "unsupported NodeCert version {}",
                cert.payload.version
            )));
        }
        if !ct_eq(
            cert.payload.cluster_fp.as_bytes(),
            ring.payload.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CertRejected("cluster_fp mismatch".into()));
        }
        if now.saturating_add(CLOCK_SKEW_SECS) < cert.payload.issued_at {
            return Err(AuthError::CertRejected("NodeCert not yet valid".into()));
        }
        if now > cert.payload.expires_at.saturating_add(CLOCK_SKEW_SECS) {
            return Err(AuthError::CertRejected("NodeCert expired".into()));
        }

        if crl.is_key_revoked(&cert.payload.issuer_key_fp) {
            return Err(AuthError::CertRevoked(format!(
                "issuer admin `{}` of node `{}` has been revoked",
                cert.payload.issuer_key_fp, cert.payload.node_id
            )));
        }
        let issuer = ring
            .find_admin(&cert.payload.issuer_key_fp)
            .ok_or_else(|| {
                AuthError::CertRejected(format!(
                    "NodeCert issuer `{}` is not an active admin in Trust Ring epoch {}",
                    cert.payload.issuer_key_fp, ring_epoch
                ))
            })?;
        let issuer_vk = issuer.verifying_key()?;
        let payload_bytes = cert.canonical_payload_bytes()?;
        issuer_vk
            .verify_domain_b64(DOMAIN_CERT, &payload_bytes, &cert.ca_sig_b64)
            .map_err(|_| AuthError::CertRejected("invalid admin signature on NodeCert".into()))?;

        let sign_pk = cert.signing_public_key()?;
        let kem_pk = cert.kem_public_key()?;
        let key_fp = sign_pk.fingerprint_hex().to_owned();

        if crl.is_revoked(cert, &key_fp) {
            return Err(AuthError::CertRevoked(format!(
                "node `{}` (serial {}) is revoked at CRL rev {}",
                cert.payload.node_id, cert.payload.serial, crl_rev
            )));
        }

        // Admin role certs MUST still be present in the active TrustRing.
        if cert.payload.role == NodeRole::Admin && !ring.has_admin_key(&key_fp) {
            return Err(AuthError::CertRevoked(format!(
                "admin node `{}` is no longer in active Trust Ring epoch {}",
                cert.payload.node_id, ring_epoch
            )));
        }

        let caller = VerifiedCaller::RemoteNode {
            node_id: cert.payload.node_id.clone(),
            key_fp,
            cert_serial: cert.payload.serial,
            role: cert.payload.role,
            tags: cert.payload.tags.clone(),
        };

        if let Ok(mut issuers) = self.verified_issuers.write() {
            if issuers.len() >= MAX_VERIFIER_CACHE_ENTRIES {
                issuers.clear();
            }
            issuers.insert(
                (cert.payload.node_id.clone(), cert.payload.serial),
                cert.payload.issuer_key_fp.clone(),
            );
        }

        if let Ok(mut cache) = self.cache.write() {
            if cache.len() >= MAX_VERIFIER_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(
                (cert_hash, crl_rev, ring_epoch),
                CachedCertEntry {
                    caller: caller.clone(),
                    expires_at: cert.payload.expires_at,
                    sign_pk: sign_pk.clone(),
                    kem_pk: kem_pk.clone(),
                },
            );
        }

        Ok(VerifiedCert {
            caller,
            sign_pk,
            kem_pk,
        })
    }
}

// ─────────────────────────────── Node Identity & Disk Store ───────────────────────────────

/// A node's local post-quantum private keys (`ML-DSA-65` + `ML-KEM-768`).
#[derive(Debug, Clone)]
pub struct NodeIdentity {
    pub signing: SigningKeypair,
    pub kem: KemKeypair,
}

impl NodeIdentity {
    pub fn generate() -> Self {
        Self {
            signing: SigningKeypair::generate(),
            kem: KemKeypair::generate(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct NodeIdentityDisk {
    version: u8,
    sign_alg: KeyAlg,
    sign_seed_b64: String,
    kem_alg: KeyAlg,
    kem_seed_b64: String,
}

/// Default identity directory: `${XDG_CONFIG_HOME:-~/.config}/anix-agent/identity`.
pub fn default_identity_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("anix-agent").join("identity");
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("anix-agent").join("identity")
}

/// Filesystem persistence for node keys, certs, Trust Ring, CRL, Policy, and Admin Ledger (`0600` on Unix).
#[derive(Debug, Clone)]
pub struct IdentityStore {
    dir: PathBuf,
}

impl IdentityStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn default_store() -> Self {
        Self::new(default_identity_dir())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn node_key_path(&self) -> PathBuf {
        self.dir.join("node_key.json")
    }

    fn node_cert_path(&self) -> PathBuf {
        self.dir.join("node_cert.json")
    }

    fn trust_ring_path(&self) -> PathBuf {
        self.dir.join("trust_ring.json")
    }

    fn crl_path(&self) -> PathBuf {
        self.dir.join("crl.json")
    }

    fn policy_path(&self) -> PathBuf {
        self.dir.join("policy.json")
    }

    fn admin_ledger_path(&self) -> PathBuf {
        self.dir.join("admin_ledger.json")
    }

    pub fn has_enrolled_identity(&self) -> bool {
        self.node_key_path().is_file()
            && self.node_cert_path().is_file()
            && self.trust_ring_path().is_file()
            && self.crl_path().is_file()
    }

    /// Load existing `NodeIdentity` or generate and persist a fresh `0600` ML-DSA-65 + ML-KEM-768 identity.
    pub fn load_or_create_node_identity(&self) -> Result<NodeIdentity, AuthError> {
        let path = self.node_key_path();
        if path.is_file() {
            let raw = fs::read_to_string(&path)
                .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
            let disk: NodeIdentityDisk = serde_json::from_str(&raw)
                .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))?;
            let signing = SigningKeypair::from_seed_b64(&disk.sign_seed_b64)?;
            let kem = KemKeypair::from_seed_b64(&disk.kem_seed_b64)?;
            return Ok(NodeIdentity { signing, kem });
        }
        let id = NodeIdentity::generate();
        self.save_node_identity(&id)?;
        Ok(id)
    }

    pub fn save_node_identity(&self, id: &NodeIdentity) -> Result<(), AuthError> {
        let disk = NodeIdentityDisk {
            version: 1,
            sign_alg: KeyAlg::MlDsa65,
            sign_seed_b64: id.signing.seed_b64(),
            kem_alg: KeyAlg::MlKem768,
            kem_seed_b64: id.kem.seed_b64(),
        };
        let json = serde_json::to_vec_pretty(&disk)
            .map_err(|e| AuthError::Storage(format!("encode node key: {e}")))?;
        write_atomic(&self.node_key_path(), &json, true)
    }

    /// Persist a freshly enrolled bundle (`trust_ring.json`, `node_cert.json`, `crl.json`, `policy.json`)
    /// and clean up any stale legacy single-CA files (`cluster_ca.key.json`, `cluster_root.pub.json`).
    pub fn save_enrolled_bundle(&self, bundle: &EnrolledBundle) -> Result<(), AuthError> {
        self.save_trust_chain(&bundle.trust_chain)?;
        let cert_json = serde_json::to_vec_pretty(&bundle.node_cert)
            .map_err(|e| AuthError::Storage(format!("encode cert: {e}")))?;
        write_atomic(&self.node_cert_path(), &cert_json, false)?;
        self.save_crl(&bundle.crl)?;
        if let Some(ref pol) = bundle.policy {
            self.save_policy(pol)?;
        } else {
            let _ = fs::remove_file(self.policy_path());
        }
        // Clean up any stale legacy v1 single-CA files so old CA keys can never collide.
        let _ = fs::remove_file(self.dir.join("cluster_ca.key.json"));
        let _ = fs::remove_file(self.dir.join("cluster_root.pub.json"));
        Ok(())
    }

    pub fn load_node_cert(&self) -> Result<NodeCert, AuthError> {
        let path = self.node_cert_path();
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))
    }

    pub fn save_trust_chain(&self, chain: &TrustChain) -> Result<(), AuthError> {
        let json = serde_json::to_vec_pretty(chain)
            .map_err(|e| AuthError::Storage(format!("encode trust ring: {e}")))?;
        write_atomic(&self.trust_ring_path(), &json, false)
    }

    pub fn load_trust_chain(&self) -> Result<TrustChain, AuthError> {
        let path = self.trust_ring_path();
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        let chain: TrustChain = serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))?;
        chain.verify()?;
        Ok(chain)
    }

    pub fn load_crl(&self) -> Result<SignedCrl, AuthError> {
        let path = self.crl_path();
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))
    }

    pub fn save_crl(&self, crl: &SignedCrl) -> Result<(), AuthError> {
        let json = serde_json::to_vec_pretty(crl)
            .map_err(|e| AuthError::Storage(format!("encode crl: {e}")))?;
        write_atomic(&self.crl_path(), &json, false)
    }

    pub fn load_policy(&self) -> Result<Option<SignedPolicy>, AuthError> {
        let path = self.policy_path();
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        let pol: SignedPolicy = serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))?;
        Ok(Some(pol))
    }

    pub fn save_policy(&self, policy: &SignedPolicy) -> Result<(), AuthError> {
        let json = serde_json::to_vec_pretty(policy)
            .map_err(|e| AuthError::Storage(format!("encode policy: {e}")))?;
        write_atomic(&self.policy_path(), &json, false)
    }

    pub fn load_admin_ledger(&self) -> Result<AdminLedger, AuthError> {
        let path = self.admin_ledger_path();
        if !path.is_file() {
            return Ok(AdminLedger::default());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))
    }

    pub fn save_admin_ledger(&self, ledger: &AdminLedger) -> Result<(), AuthError> {
        let json = serde_json::to_vec_pretty(ledger)
            .map_err(|e| AuthError::Storage(format!("encode admin ledger: {e}")))?;
        write_atomic(&self.admin_ledger_path(), &json, true)
    }

    /// Persist all updated cluster governance artifacts from an [`AdminAuthority`] (`trust_ring.json`,
    /// `crl.json`, optional `policy.json`, and `admin_ledger.json`).
    pub fn save_admin_authority(&self, auth: &AdminAuthority) -> Result<(), AuthError> {
        self.save_trust_chain(&auth.trust_chain())?;
        self.save_crl(&auth.crl())?;
        if let Some(pol) = auth.policy() {
            self.save_policy(&pol)?;
        }
        self.save_admin_ledger(auth.ledger())?;
        Ok(())
    }

    /// Load a ready-to-use `CertVerifier` (including persisted `TrustChain`, `SignedCrl`, and `SignedPolicy`).
    pub fn load_verifier(&self) -> Result<CertVerifier, AuthError> {
        let chain = self.load_trust_chain()?;
        let crl = self.load_crl()?;
        let verifier = CertVerifier::new(chain, crl)?;
        if let Ok(Some(pol)) = self.load_policy() {
            let _ = verifier.update_policy(pol);
        }
        Ok(verifier)
    }

    /// Load an [`AdminAuthority`] if this enrolled node is an active admin in the Cluster Trust Ring.
    /// Returns `Ok(None)` if this node is not enrolled or is a non-admin (`worker`/`readonly`).
    pub fn load_admin_authority(
        &self,
        identity: Arc<NodeIdentity>,
        cert: &NodeCert,
        verifier: Arc<CertVerifier>,
    ) -> Result<Option<AdminAuthority>, AuthError> {
        if cert.payload.role != NodeRole::Admin {
            return Ok(None);
        }
        let fp = identity.signing.public_key().fingerprint_hex();
        if !verifier.current_ring().has_admin_key(fp) {
            return Ok(None);
        }
        let ledger = self.load_admin_ledger().unwrap_or_default();
        Ok(Some(AdminAuthority::new(
            cert.payload.node_id.clone(),
            identity,
            verifier,
            ledger,
        )))
    }

    /// Load this node's [`AdminAuthority`] if already an active admin, OR bootstrap a brand-new
    /// genesis cluster (`epoch = 1`) ONLY when this node is NOT yet enrolled in any cluster.
    ///
    /// **CRITICAL SAFETY INVARIANT**: If this node is already enrolled as a non-admin (`worker` /
    /// `readonly`) or revoked admin, this method ALWAYS returns an error and NEVER overwrites the
    /// existing enrolled cluster identity!
    pub fn bootstrap_or_load_admin(
        &self,
        node_id: &str,
        cluster_id: Option<&str>,
    ) -> Result<(AdminAuthority, Arc<NodeIdentity>, NodeCert), AuthError> {
        if self.has_enrolled_identity() {
            let identity = Arc::new(self.load_or_create_node_identity()?);
            let cert = self.load_node_cert()?;
            let verifier = Arc::new(self.load_verifier()?);
            if let Some(auth) =
                self.load_admin_authority(Arc::clone(&identity), &cert, Arc::clone(&verifier))?
            {
                return Ok((auth, identity, cert));
            }
            return Err(AuthError::CertRejected(format!(
                "this node `{}` is already enrolled in cluster `{}` as `{}` (not an active admin in Trust Ring epoch {}); run this command on any `admin` node instead",
                cert.payload.node_id,
                verifier.cluster_id(),
                cert.payload.role.as_str(),
                verifier.ring_epoch()
            )));
        }

        // Brand-new node: bootstrap genesis cluster (`epoch = 1`) with this node as founding admin.
        let identity = Arc::new(self.load_or_create_node_identity()?);
        let cid = cluster_id
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("hive-{}", node_id.to_ascii_lowercase()));
        let chain = TrustChain::generate_genesis(&cid, node_id, &identity.signing)?;
        let now = now_unix_secs();
        let crl = SignedCrl::sign(
            CrlPayload {
                version: 1,
                cluster_fp: chain.cluster_fp().to_owned(),
                rev: 1,
                updated_at: now,
                revoked_nodes: Vec::new(),
                revoked_serials: Vec::new(),
                revoked_key_fps: Vec::new(),
            },
            &identity.signing,
        )?;
        let verifier = Arc::new(CertVerifier::new(chain.clone(), crl.clone())?);
        let mut ledger = AdminLedger::default();
        let serial = generate_cert_serial();
        let payload = NodeCertPayload {
            version: 1,
            serial,
            cluster_fp: chain.cluster_fp().to_owned(),
            node_id: node_id.to_owned(),
            role: NodeRole::Admin,
            tags: Vec::new(),
            sign_alg: KeyAlg::MlDsa65,
            sign_pk_b64: identity.signing.public_key().to_b64(),
            kem_alg: KeyAlg::MlKem768,
            kem_pk_b64: identity.kem.public_key().to_b64(),
            issued_at: now,
            expires_at: now.saturating_add(DEFAULT_CERT_TTL_SECS),
            issuer_key_fp: identity.signing.public_key().fingerprint_hex().to_owned(),
        };
        let cert = NodeCert::sign(payload, &identity.signing)?;
        ledger.issued.push(IssuedCertRecord {
            serial,
            node_id: node_id.to_owned(),
            role: NodeRole::Admin,
            tags: Vec::new(),
            key_fp: identity.signing.public_key().fingerprint_hex().to_owned(),
            issued_at: now,
            expires_at: cert.payload.expires_at,
            revoked: false,
        });
        let auth = AdminAuthority::new(node_id.to_owned(), Arc::clone(&identity), verifier, ledger);
        self.save_enrolled_bundle(&EnrolledBundle {
            trust_chain: chain,
            node_cert: cert.clone(),
            crl,
            policy: None,
        })?;
        self.save_admin_ledger(auth.ledger())?;
        Ok((auth, identity, cert))
    }
}

pub(crate) fn write_atomic(path: &Path, data: &[u8], secret: bool) -> Result<(), AuthError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AuthError::Storage(format!("mkdir {}: {e}", parent.display())))?;
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = path.with_extension(format!(
        "tmp.{}",
        crate::crypto::hex_encode(&random_bytes::<6>())
    ));
    fs::write(&tmp, data)
        .map_err(|e| AuthError::Storage(format!("write {}: {e}", tmp.display())))?;
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = secret;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        AuthError::Storage(format!("rename {}: {e}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(label: &str) -> (PathBuf, IdentityStore) {
        let dir = std::env::temp_dir().join(format!(
            "hive-auth-test-{label}-{}",
            crate::crypto::hex_encode(&random_bytes::<8>())
        ));
        let store = IdentityStore::new(&dir);
        (dir, store)
    }

    #[test]
    fn cleanup_panic_and_poison_cannot_disable_crl_updates() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (dir, store) = temp_store("cleanup");
        let (mut admin, _, cert) = store.bootstrap_or_load_admin("host", None).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let verifier = store.load_verifier().unwrap().with_crl_callback(move |_| {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("cleanup");
            }
        });
        let caller = verifier.verify_cert(&cert, now_unix_secs()).unwrap().caller;
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _lock = verifier.crl_callback.lock().unwrap();
            let _write = verifier.crl.write().unwrap();
            panic!("poison");
        }));
        assert!(verifier.caller_revoked(&caller));
        assert!(verifier.session_revoked(&caller, ""));
        assert!(verifier.verify_cert(&cert, now_unix_secs()).is_err());
        for name in ["phone", "tablet"] {
            let crl = admin.revoke_node(name).unwrap().crl;
            assert!(verifier.update_crl(crl.clone()).unwrap());
            assert_eq!(verifier.crl_rev(), crl.payload.rev);
            assert!(
                verifier
                    .current_crl()
                    .payload
                    .revoked_nodes
                    .contains(&name.to_owned())
            );
        }
        assert!(!verifier.caller_revoked(&caller));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn leaderless_multi_admin_enroll_founder_revocation_and_independence() {
        let (dir_a, store_a) = temp_store("admin-a");
        let (dir_b, store_b) = temp_store("admin-b");
        let (dir_c, store_c) = temp_store("worker-c");

        // 1. Node A bootstraps genesis cluster (epoch 1)
        let (mut auth_a, _id_a, cert_a) = store_a
            .bootstrap_or_load_admin("node-a", Some("hive-leaderless"))
            .unwrap();
        assert_eq!(auth_a.verifier().ring_epoch(), 1);
        assert_eq!(cert_a.payload.role, NodeRole::Admin);

        // 2. Node A invites Node B as peer-equal Admin (epoch advances 1 -> 2)
        let tkt_b = auth_a
            .issue_ticket(
                "100.64.0.1:19001",
                Some("http://49.234.221.216:39777".into()),
                NodeRole::Admin,
                vec!["vps".into()],
                600,
                1,
            )
            .unwrap();
        let encoded_b = tkt_b.encode_token().unwrap();
        assert!(EnrollmentTicket::is_ticket_string(&encoded_b));
        assert!(
            encoded_b.len() < 420,
            "ticket with relay metadata should stay compact, got {} chars",
            encoded_b.len()
        );
        let decoded_b = EnrollmentTicket::decode_token(&encoded_b).unwrap();
        assert_eq!(decoded_b, tkt_b);

        let id_b = store_b.load_or_create_node_identity().unwrap();
        let req_b = build_enroll_request(&decoded_b, "node-b", &id_b).unwrap();
        let out_b = auth_a.process_enroll_request(&req_b).unwrap();
        assert!(out_b.new_ring.is_some());
        assert_eq!(auth_a.verifier().ring_epoch(), 2);

        // Ticket replay MUST be rejected
        assert!(matches!(
            auth_a.process_enroll_request(&req_b),
            Err(AuthError::TicketRejected(_))
        ));

        // Node B opens response -> automatically self-signs its own Admin NodeCert!
        let bundle_b = open_enroll_response(&out_b.response, &id_b, &decoded_b).unwrap();
        assert_eq!(
            bundle_b.node_cert.payload.issuer_key_fp,
            id_b.signing.public_key().fingerprint_hex()
        );
        store_b.save_enrolled_bundle(&bundle_b).unwrap();

        // 3. Node A is now COMPLETELY GONE / OFFLINE.
        //    Node B independently loads AdminAuthority and invites Worker C!
        let (mut auth_b, _id_b_arc, cert_b) =
            store_b.bootstrap_or_load_admin("node-b", None).unwrap();
        assert_eq!(auth_b.verifier().ring_epoch(), 2);
        assert_eq!(auth_b.cluster_fp(), auth_a.cluster_fp());

        let tkt_c = auth_b
            .issue_ticket(
                "49.234.221.216:39778",
                None,
                NodeRole::Worker,
                vec!["gpu".into()],
                600,
                1,
            )
            .unwrap();
        let id_c = store_c.load_or_create_node_identity().unwrap();
        let req_c = build_enroll_request(&tkt_c, "node-c", &id_c).unwrap();
        let out_c = auth_b.process_enroll_request(&req_c).unwrap();
        assert!(out_c.new_ring.is_none()); // worker does not advance TrustRing
        let bundle_c = open_enroll_response(&out_c.response, &id_c, &tkt_c).unwrap();
        store_c.save_enrolled_bundle(&bundle_c).unwrap();

        // 4. Worker C tries to run `bootstrap_or_load_admin` -> MUST BE HARD-REJECTED
        //    and MUST NOT overwrite its enrolled identity!
        let worker_err = store_c.bootstrap_or_load_admin("node-c", None);
        assert!(matches!(worker_err, Err(AuthError::CertRejected(_))));
        assert_eq!(
            store_c.load_trust_chain().unwrap().cluster_fp(),
            auth_a.cluster_fp()
        );

        // 5. Node B revokes FOUNDING Node A! (epoch 2 -> 3, CRL rev 1 -> 2)
        let rev_a = auth_b.revoke_node("node-a").unwrap();
        assert!(rev_a.new_ring.is_some());
        assert_eq!(auth_b.verifier().ring_epoch(), 3);
        assert_eq!(rev_a.crl.payload.rev, 2);

        // Anti-lockout guard: Node B CANNOT revoke itself (last remaining admin!)
        assert!(matches!(
            auth_b.revoke_node("node-b"),
            Err(AuthError::CertRejected(_))
        ));

        // 6. Worker C receives ring@3 + CRL@2 -> Node A is rejected, while Node B (self-signed!)
        //    and Worker C (signed by B) remain 100% VALID!
        let verifier_c = store_c.load_verifier().unwrap();
        assert!(
            verifier_c
                .update_trust_ring(&[rev_a.new_ring.unwrap()])
                .unwrap()
        );
        assert!(verifier_c.update_crl(rev_a.crl).unwrap());

        let now = now_unix_secs();
        assert!(matches!(
            verifier_c.verify_cert(&cert_a, now),
            Err(AuthError::CertRevoked(_))
        ));
        assert!(verifier_c.verify_cert(&cert_b, now).is_ok());
        assert!(verifier_c.verify_cert(&bundle_c.node_cert, now).is_ok());

        // 7. Node B signs a cluster ACL policy while Node A is revoked -> Worker C verifies it!
        let pol = auth_b.sign_policy(vec![]).unwrap();
        assert!(verifier_c.update_policy(pol).unwrap());

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
        let _ = fs::remove_dir_all(&dir_c);
    }

    #[test]
    fn mitm_wrong_cluster_rejected_by_pinned_ticket() {
        let (dir_real, store_real) = temp_store("real");
        let (dir_evil, store_evil) = temp_store("evil");
        let (mut real_auth, _, _) = store_real
            .bootstrap_or_load_admin("real-admin", Some("real"))
            .unwrap();
        let (mut evil_auth, _, _) = store_evil
            .bootstrap_or_load_admin("evil-admin", Some("evil"))
            .unwrap();
        let worker_id = NodeIdentity::generate();

        let real_ticket = real_auth
            .issue_ticket("100.64.0.1:19001", None, NodeRole::Worker, vec![], 600, 1)
            .unwrap();

        let (evil_cert, _) = evil_auth
            .issue_node_cert(
                "win-gpu",
                NodeRole::Worker,
                vec![],
                worker_id.signing.public_key(),
                worker_id.kem.public_key(),
                3600,
            )
            .unwrap();
        let evil_bundle = EnrolledBundle {
            trust_chain: evil_auth.trust_chain(),
            node_cert: evil_cert,
            crl: evil_auth.crl(),
            policy: None,
        };
        let bytes = serde_json::to_vec(&evil_bundle).unwrap();
        let (ct, ss) = worker_id.kem.public_key().encapsulate();
        let sec = real_ticket.secret_bytes().unwrap();
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&ss);
        combined[32..].copy_from_slice(&sec);
        let mut key = [0u8; 32];
        hkdf_sha256(&combined, &ct, b"anix-enroll-resp-v1", &mut key).unwrap();
        let nonce = random_bytes::<12>();
        let enc = aead_seal(&key, &nonce, b"anix-enroll-resp-v1", &bytes).unwrap();
        let fake_resp = EnrollResponse {
            version: 1,
            kem_ct_b64: b64_encode(&ct),
            nonce_b64: b64_encode(&nonce),
            ciphertext_b64: b64_encode(&enc),
        };

        let res = open_enroll_response(&fake_resp, &worker_id, &real_ticket);
        assert!(matches!(res, Err(AuthError::CertRejected(_))));

        let _ = fs::remove_dir_all(&dir_real);
        let _ = fs::remove_dir_all(&dir_evil);
    }
}
