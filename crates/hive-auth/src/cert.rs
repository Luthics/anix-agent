//! Cluster Certificate Authority (ML-DSA-65), Node Certificates, Monotonic CRLs,
//! Single-Use Enrollment Tickets, Caching Verifier, and `0600` Identity Store.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::acl::{AclRule, VerifiedCaller};
use crate::crypto::{
    AuthError, KemKeypair, KemPublicKey, KeyAlg, SigningKeypair, SigningPublicKey, aead_open,
    aead_seal, b64_decode, b64_encode, ct_eq, hkdf_sha256, random_bytes, sha256,
};

const DOMAIN_CERT: &[u8] = b"anix-node-cert-v1";
const DOMAIN_CRL: &[u8] = b"anix-crl-v1";
const DOMAIN_POLICY: &[u8] = b"anix-policy-v1";
const DOMAIN_ENROLL_PROOF: &[u8] = b"anix-enroll-proof-v1";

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

/// Built-in node authorization role stamped into every CA-signed `NodeCert`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeRole {
    /// Full cluster control (Workbench read/write, HITL, all capabilities).
    Admin,
    /// Compute / Agent worker (`mesh:gossip`, `ping.*`, configured `cap:*`; no Workbench takeover or `spawn.*`).
    Worker,
    /// Read-only observer (topology + read-only Workbench; no prompts, no `spawn.*`).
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

/// Public root of trust distributed to every node in a Hive cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterRootPub {
    pub version: u8,
    pub cluster_id: String,
    pub alg: KeyAlg,
    pub root_pk_b64: String,
    /// Lowercase 64-char SHA-256 hex of `root_pk` bytes.
    pub cluster_fp: String,
}

impl ClusterRootPub {
    pub fn verifying_key(&self) -> Result<SigningPublicKey, AuthError> {
        if self.alg != KeyAlg::MlDsa65 {
            return Err(AuthError::CertRejected(format!(
                "unsupported root CA alg `{}`",
                self.alg.as_str()
            )));
        }
        let pk = SigningPublicKey::from_b64(&self.root_pk_b64)?;
        if !ct_eq(
            pk.fingerprint_hex().as_bytes(),
            self.cluster_fp.to_ascii_lowercase().as_bytes(),
        ) {
            return Err(AuthError::CertRejected(
                "cluster root public key does not match cluster_fp".into(),
            ));
        }
        Ok(pk)
    }
}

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
}

/// Cluster-CA-signed Node Identity Certificate (ML-DSA-65).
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

/// Monotonic, CA-signed Revocation List gossiped across every handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCrl {
    pub payload: CrlPayload,
    pub ca_sig_b64: String,
}

impl SignedCrl {
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, AuthError> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("crl encode: {e}")))
    }

    pub fn verify(&self, root: &ClusterRootPub) -> Result<(), AuthError> {
        if self.payload.version != 1 {
            return Err(AuthError::CrlRejected(format!(
                "unsupported CRL version {}",
                self.payload.version
            )));
        }
        if !ct_eq(
            self.payload.cluster_fp.as_bytes(),
            root.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CrlRejected("CRL cluster_fp mismatch".into()));
        }
        let root_vk = root.verifying_key()?;
        let bytes = self.canonical_payload_bytes()?;
        root_vk
            .verify_domain_b64(DOMAIN_CRL, &bytes, &self.ca_sig_b64)
            .map_err(|_| AuthError::CrlRejected("invalid CRL CA signature".into()))
    }

    pub fn is_revoked(&self, cert: &NodeCert, key_fp: &str) -> bool {
        self.payload.revoked_serials.contains(&cert.payload.serial)
            || self
                .payload
                .revoked_nodes
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&cert.payload.node_id))
            || self
                .payload
                .revoked_key_fps
                .iter()
                .any(|fp| fp.eq_ignore_ascii_case(key_fp))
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

/// Monotonic, CA-signed cluster ACL policy gossiped across `APQT/1` handshakes and `POST /v1/policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedPolicy {
    pub payload: PolicyPayload,
    pub ca_sig_b64: String,
}

impl SignedPolicy {
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, AuthError> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("policy encode: {e}")))
    }

    pub fn verify(&self, root: &ClusterRootPub) -> Result<(), AuthError> {
        if self.payload.version != 1 {
            return Err(AuthError::CertRejected(format!(
                "unsupported policy version {}",
                self.payload.version
            )));
        }
        if !ct_eq(
            self.payload.cluster_fp.as_bytes(),
            root.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CertRejected("policy cluster_fp mismatch".into()));
        }
        let root_vk = root.verifying_key()?;
        let bytes = self.canonical_payload_bytes()?;
        root_vk
            .verify_domain_b64(DOMAIN_POLICY, &bytes, &self.ca_sig_b64)
            .map_err(|_| AuthError::CertRejected("invalid policy CA signature".into()))
    }
}

/// Compact, Post-Quantum MITM-pinned Enrollment Ticket payload (~230 chars encoded!).
///
/// Security properties (zero classical ECC / Ed25519):
/// - `secret_b64`: 256-bit CSPRNG one-time secret (128-bit post-quantum Grover security)
///   authenticating & encrypting the enrollment request (`HKDF-SHA256` + `ChaCha20-Poly1305`).
/// - `cluster_fp`: 256-bit SHA-256 fingerprint of the Cluster Root `ML-DSA-65` public key,
///   completely preventing first-join MITM.
/// - The CA's response is additionally encapsulated to the joining node's `ML-KEM-768` public key
///   and carries an `ML-DSA-65` CA-signed `NodeCert` + `SignedCrl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketPayload {
    #[serde(rename = "v")]
    pub version: u8,
    #[serde(rename = "id")]
    pub ticket_id: String,
    /// Seed `host:port` where `POST /v1/enroll` is served.
    #[serde(rename = "a")]
    pub seed_addr: String,
    /// 64-char hex SHA-256 fingerprint of Cluster Root CA `ML-DSA-65` pubkey (pinned anti-MITM).
    #[serde(rename = "fp")]
    pub cluster_fp: String,
    /// 256-bit CSPRNG one-time enrollment secret (base64url).
    #[serde(rename = "s")]
    pub secret_b64: String,
    #[serde(rename = "e")]
    pub expires_at: u64,
}

/// Compact Post-Quantum Enrollment Ticket encoded as `anixjoin1_<base64url(json)>` (~250 chars).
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

/// Encrypted enrollment request sent by a joining node to `POST /v1/enroll`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub version: u8,
    pub ticket_id: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    /// Client's ML-KEM-768 public key so the seed encapsulates the `EnrollResponse` back.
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

/// Encrypted enrollment response returned by `POST /v1/enroll`.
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
    pub cluster_root: ClusterRootPub,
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
        b"anix-enroll-req-v2",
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
        version: 2,
        ticket_id: ticket.payload.ticket_id.clone(),
        nonce_b64: b64_encode(&nonce),
        ciphertext_b64: b64_encode(&ct),
        client_kem_pk_b64: kem_pk_b64,
    })
}

/// Decrypt and verify an `EnrollResponse` using the joining node's `ML-KEM-768` keypair and pinned `ticket`.
pub fn open_enroll_response(
    resp: &EnrollResponse,
    identity: &NodeIdentity,
    ticket: &EnrollmentTicket,
) -> Result<EnrolledBundle, AuthError> {
    if resp.version != 2 {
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
    hkdf_sha256(&combined, &kem_ct, b"anix-enroll-resp-v2", &mut key)?;
    combined.zeroize();
    let plain_bytes = aead_open(&key, &nonce, b"anix-enroll-resp-v2", &ciphertext)?;
    key.zeroize();

    let bundle: EnrolledBundle = serde_json::from_slice(&plain_bytes)
        .map_err(|e| AuthError::CertRejected(format!("malformed enrolled bundle: {e}")))?;

    // CRITICAL anti-MITM check: verify returned ClusterRootPub matches pinned ticket.cluster_fp!
    if !ct_eq(
        bundle.cluster_root.cluster_fp.as_bytes(),
        ticket.payload.cluster_fp.as_bytes(),
    ) {
        return Err(AuthError::CertRejected(
            "MITM detected: returned cluster_fp does not match pinned ticket cluster_fp".into(),
        ));
    }
    // Verify Root CA key self-consistency, CRL signature, optional SignedPolicy, and our issued NodeCert!
    let verifier = CertVerifier::new(bundle.cluster_root.clone(), bundle.crl.clone())?;
    if let Some(ref pol) = bundle.policy {
        pol.verify(&bundle.cluster_root)?;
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
    Ok(bundle)
}

// ─────────────────────────────── Cluster CA & Ticket Ledger ───────────────────────────────

/// Record of a certificate issued by the Cluster CA (for `anix-agent hive certs` & revocation).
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
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TicketUsageRecord {
    ticket_id: String,
    secret_b64: String,
    role: NodeRole,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    max_uses: u32,
    used: u32,
    expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClusterCaDisk {
    version: u8,
    cluster_id: String,
    root_seed_b64: String,
    next_serial: u64,
    issued: Vec<IssuedCertRecord>,
    #[serde(default)]
    tickets: BTreeMap<String, TicketUsageRecord>,
}

/// Self-hosted Post-Quantum Cluster Certificate Authority (lives only on the CA/primary node).
#[derive(Debug)]
pub struct ClusterCa {
    cluster_id: String,
    root_kp: SigningKeypair,
    root_pub: ClusterRootPub,
    next_serial: u64,
    issued: Vec<IssuedCertRecord>,
    tickets: BTreeMap<String, TicketUsageRecord>,
    crl: SignedCrl,
    policy: Option<SignedPolicy>,
}

impl ClusterCa {
    /// Initialize a brand-new Cluster CA with a fresh ML-DSA-65 root keypair.
    pub fn generate(cluster_id: impl Into<String>) -> Result<Self, AuthError> {
        let cluster_id = cluster_id.into();
        let root_kp = SigningKeypair::generate();
        let root_pub = ClusterRootPub {
            version: 1,
            cluster_id: cluster_id.clone(),
            alg: KeyAlg::MlDsa65,
            root_pk_b64: root_kp.public_key().to_b64(),
            cluster_fp: root_kp.public_key().fingerprint_hex().to_owned(),
        };
        let crl = Self::sign_crl_payload(
            &root_kp,
            CrlPayload {
                version: 1,
                cluster_fp: root_pub.cluster_fp.clone(),
                rev: 1,
                updated_at: now_unix_secs(),
                revoked_nodes: Vec::new(),
                revoked_serials: Vec::new(),
                revoked_key_fps: Vec::new(),
            },
        )?;
        Ok(Self {
            cluster_id,
            root_kp,
            root_pub,
            next_serial: 1,
            issued: Vec::new(),
            tickets: BTreeMap::new(),
            crl,
            policy: None,
        })
    }

    pub fn cluster_id(&self) -> &str {
        &self.cluster_id
    }

    pub fn root_pub(&self) -> &ClusterRootPub {
        &self.root_pub
    }

    pub fn crl(&self) -> &SignedCrl {
        &self.crl
    }

    pub fn policy(&self) -> Option<&SignedPolicy> {
        self.policy.as_ref()
    }

    /// Sign a new monotonic cluster-wide ACL policy revision with the Cluster CA `ML-DSA-65` key.
    pub fn sign_policy(&mut self, rules: Vec<AclRule>) -> Result<SignedPolicy, AuthError> {
        let next_rev = self
            .policy
            .as_ref()
            .map(|p| p.payload.rev.saturating_add(1))
            .unwrap_or(1);
        let payload = PolicyPayload {
            version: 1,
            cluster_fp: self.root_pub.cluster_fp.clone(),
            rev: next_rev,
            updated_at: now_unix_secs(),
            rules,
        };
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("policy encode: {e}")))?;
        let ca_sig_b64 = self.root_kp.sign_domain_b64(DOMAIN_POLICY, &bytes);
        let signed = SignedPolicy {
            payload,
            ca_sig_b64,
        };
        self.policy = Some(signed.clone());
        Ok(signed)
    }

    pub fn issued_certs(&self) -> &[IssuedCertRecord] {
        &self.issued
    }

    fn sign_crl_payload(
        root_kp: &SigningKeypair,
        payload: CrlPayload,
    ) -> Result<SignedCrl, AuthError> {
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("crl encode: {e}")))?;
        let ca_sig_b64 = root_kp.sign_domain_b64(DOMAIN_CRL, &bytes);
        Ok(SignedCrl {
            payload,
            ca_sig_b64,
        })
    }

    /// Issue a signed `NodeCert` for a node's public keys.
    pub fn issue_node_cert(
        &mut self,
        node_id: impl Into<String>,
        role: NodeRole,
        tags: Vec<String>,
        sign_pk: &SigningPublicKey,
        kem_pk: &KemPublicKey,
        ttl_secs: u64,
    ) -> Result<NodeCert, AuthError> {
        let now = now_unix_secs();
        let serial = self.next_serial;
        self.next_serial = self.next_serial.saturating_add(1);
        let node_id = node_id.into();
        let payload = NodeCertPayload {
            version: 1,
            serial,
            cluster_fp: self.root_pub.cluster_fp.clone(),
            node_id: node_id.clone(),
            role,
            tags: tags.clone(),
            sign_alg: KeyAlg::MlDsa65,
            sign_pk_b64: sign_pk.to_b64(),
            kem_alg: KeyAlg::MlKem768,
            kem_pk_b64: kem_pk.to_b64(),
            issued_at: now,
            expires_at: now.saturating_add(ttl_secs.max(60)),
        };
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| AuthError::InvalidEncoding(format!("cert encode: {e}")))?;
        let ca_sig_b64 = self.root_kp.sign_domain_b64(DOMAIN_CERT, &bytes);

        self.issued.push(IssuedCertRecord {
            serial,
            node_id,
            role,
            tags,
            key_fp: sign_pk.fingerprint_hex().to_owned(),
            issued_at: now,
            expires_at: payload.expires_at,
            revoked: false,
        });

        Ok(NodeCert {
            payload,
            ca_sig_b64,
        })
    }

    /// Issue a compact (~240 char) bounded-use, short-lived `EnrollmentTicket`
    /// carrying a 256-bit PQ one-time secret and pinning `cluster_fp`.
    pub fn issue_ticket(
        &mut self,
        seed_addr: impl Into<String>,
        _seed_kem_pk: &KemPublicKey,
        role: NodeRole,
        tags: Vec<String>,
        ttl_secs: u64,
        max_uses: u32,
    ) -> Result<EnrollmentTicket, AuthError> {
        let now = now_unix_secs();
        let id_bytes = random_bytes::<8>();
        let ticket_id = format!("tkt_{}", crate::crypto::hex_encode(&id_bytes));
        let mut secret = random_bytes::<32>();
        let secret_b64 = b64_encode(&secret);
        secret.zeroize();
        let max_uses = max_uses.max(1);
        let expires_at = now.saturating_add(ttl_secs.max(30));

        let payload = TicketPayload {
            version: 2,
            ticket_id: ticket_id.clone(),
            seed_addr: seed_addr.into(),
            cluster_fp: self.root_pub.cluster_fp.clone(),
            secret_b64: secret_b64.clone(),
            expires_at,
        };

        self.tickets.insert(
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
        // Opportunistically prune expired tickets.
        self.tickets
            .retain(|_, rec| rec.expires_at + CLOCK_SKEW_SECS >= now);

        Ok(EnrollmentTicket { payload })
    }

    /// Process an encrypted `EnrollRequest` on the CA/seed host, burn one use of the ticket,
    /// issue a fresh `NodeCert`, and return an ML-KEM-768 + ticket-hybrid encrypted `EnrollResponse`.
    pub fn process_enroll_request(
        &mut self,
        req: &EnrollRequest,
        _seed_kem: &KemKeypair,
    ) -> Result<(EnrollResponse, NodeCert), AuthError> {
        if req.version != 2 {
            return Err(AuthError::TicketRejected(format!(
                "unsupported enroll request version {}",
                req.version
            )));
        }

        // 1. Lookup ticket in CA ledger & check expiry + remaining uses.
        let now = now_unix_secs();
        let (mut ticket_sec, role, tags) = {
            let rec = self.tickets.get(&req.ticket_id).ok_or_else(|| {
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
            b"anix-enroll-req-v2",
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

        // 4. Burn one ticket use & issue NodeCert.
        if let Some(rec) = self.tickets.get_mut(&req.ticket_id) {
            rec.used += 1;
        }
        let cert = self.issue_node_cert(
            clean_node_id.to_owned(),
            role,
            tags,
            &sign_pk,
            &kem_pk,
            DEFAULT_CERT_TTL_SECS,
        )?;

        // 5. Encrypt EnrolledBundle back using hybrid ML-KEM-768 + ticket secret.
        let bundle = EnrolledBundle {
            cluster_root: self.root_pub.clone(),
            node_cert: cert.clone(),
            crl: self.crl.clone(),
            policy: self.policy.clone(),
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
        hkdf_sha256(&combined, &resp_ct, b"anix-enroll-resp-v2", &mut resp_key)?;
        combined.zeroize();
        let resp_nonce = random_bytes::<12>();
        let resp_ciphertext = aead_seal(
            &resp_key,
            &resp_nonce,
            b"anix-enroll-resp-v2",
            &bundle_bytes,
        )?;
        resp_key.zeroize();

        Ok((
            EnrollResponse {
                version: 2,
                kem_ct_b64: b64_encode(&resp_ct),
                nonce_b64: b64_encode(&resp_nonce),
                ciphertext_b64: b64_encode(&resp_ciphertext),
            },
            cert,
        ))
    }

    /// Revoke a node by `node_id` (and all its issued serials & key fingerprints),
    /// publishing a fresh monotonically incremented `SignedCrl`.
    pub fn revoke_node(&mut self, node_id: &str) -> Result<SignedCrl, AuthError> {
        let mut nodes: BTreeSet<String> = self.crl.payload.revoked_nodes.iter().cloned().collect();
        let mut serials: BTreeSet<u64> = self.crl.payload.revoked_serials.iter().copied().collect();
        let mut key_fps: BTreeSet<String> =
            self.crl.payload.revoked_key_fps.iter().cloned().collect();

        nodes.insert(node_id.to_owned());
        for rec in &mut self.issued {
            if rec.node_id.eq_ignore_ascii_case(node_id) {
                rec.revoked = true;
                serials.insert(rec.serial);
                key_fps.insert(rec.key_fp.clone());
            }
        }

        let next_payload = CrlPayload {
            version: 1,
            cluster_fp: self.root_pub.cluster_fp.clone(),
            rev: self.crl.payload.rev.saturating_add(1),
            updated_at: now_unix_secs(),
            revoked_nodes: nodes.into_iter().collect(),
            revoked_serials: serials.into_iter().collect(),
            revoked_key_fps: key_fps.into_iter().collect(),
        };
        self.crl = Self::sign_crl_payload(&self.root_kp, next_payload)?;
        Ok(self.crl.clone())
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

/// Thread-safe Cluster CA certificate verifier with `(cert_hash, crl_rev)` cache.
///
/// Once a peer's `NodeCert` is verified against the Cluster Root CA, subsequent handshakes or
/// Relay checks reuse the cached result in ~nanoseconds (**0 ms ML-DSA-65 CA verify**) until
/// either `crl.rev` advances or the certificate expires.
#[derive(Debug)]
pub struct CertVerifier {
    root: ClusterRootPub,
    root_vk: SigningPublicKey,
    crl: RwLock<SignedCrl>,
    policy: RwLock<Option<SignedPolicy>>,
    cache: RwLock<HashMap<([u8; 32], u64), CachedCertEntry>>,
}

impl CertVerifier {
    pub fn new(root: ClusterRootPub, crl: SignedCrl) -> Result<Self, AuthError> {
        let root_vk = root.verifying_key()?;
        crl.verify(&root)?;
        Ok(Self {
            root,
            root_vk,
            crl: RwLock::new(crl),
            policy: RwLock::new(None),
            cache: RwLock::new(HashMap::new()),
        })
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

    /// Merge a newer CA-signed `SignedPolicy` received from handshake or `POST /v1/policy`.
    ///
    /// Returns `Ok(true)` if the policy advanced to a strictly higher revision.
    pub fn update_policy(&self, candidate: SignedPolicy) -> Result<bool, AuthError> {
        candidate.verify(&self.root)?;
        let mut guard = self.policy.write().expect("policy lock");
        let cur_rev = guard.as_ref().map(|p| p.payload.rev).unwrap_or(0);
        if candidate.payload.rev <= cur_rev {
            return Ok(false);
        }
        *guard = Some(candidate);
        Ok(true)
    }

    pub fn root_pub(&self) -> &ClusterRootPub {
        &self.root
    }

    pub fn current_crl(&self) -> SignedCrl {
        self.crl.read().expect("crl lock").clone()
    }

    pub fn crl_rev(&self) -> u64 {
        self.crl.read().expect("crl lock").payload.rev
    }

    /// Merge a newer `SignedCrl` received from a peer handshake or gossip.
    ///
    /// Returns `Ok(true)` if the CRL advanced to a higher revision.
    pub fn update_crl(&self, candidate: SignedCrl) -> Result<bool, AuthError> {
        candidate.verify(&self.root)?;
        let mut guard = self.crl.write().expect("crl lock");
        if candidate.payload.rev <= guard.payload.rev {
            return Ok(false);
        }
        *guard = candidate;
        // Clear stale cache entries on revocation update.
        if let Ok(mut cache) = self.cache.write() {
            cache.clear();
        }
        Ok(true)
    }

    /// Verify a `NodeCert` against the Cluster Root CA, expiry window, and live CRL.
    pub fn verify_cert(&self, cert: &NodeCert, now: u64) -> Result<VerifiedCert, AuthError> {
        let cert_hash = cert.cert_hash()?;
        let crl = self.crl.read().expect("crl lock").clone();
        let crl_rev = crl.payload.rev;

        // Fast path: cache hit on `(cert_hash, crl_rev)` (zero ML-DSA verify!).
        if let Ok(cache) = self.cache.read()
            && let Some(entry) = cache.get(&(cert_hash, crl_rev))
            && now <= entry.expires_at.saturating_add(CLOCK_SKEW_SECS)
        {
            return Ok(VerifiedCert {
                caller: entry.caller.clone(),
                sign_pk: entry.sign_pk.clone(),
                kem_pk: entry.kem_pk.clone(),
            });
        }

        // Slow path: full ML-DSA-65 CA signature verification.
        if cert.payload.version != 1 {
            return Err(AuthError::CertRejected(format!(
                "unsupported NodeCert version {}",
                cert.payload.version
            )));
        }
        if !ct_eq(
            cert.payload.cluster_fp.as_bytes(),
            self.root.cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CertRejected("cluster_fp mismatch".into()));
        }
        if now.saturating_add(CLOCK_SKEW_SECS) < cert.payload.issued_at {
            return Err(AuthError::CertRejected("NodeCert not yet valid".into()));
        }
        if now > cert.payload.expires_at.saturating_add(CLOCK_SKEW_SECS) {
            return Err(AuthError::CertRejected("NodeCert expired".into()));
        }

        let payload_bytes = cert.canonical_payload_bytes()?;
        self.root_vk
            .verify_domain_b64(DOMAIN_CERT, &payload_bytes, &cert.ca_sig_b64)
            .map_err(|_| AuthError::CertRejected("invalid CA signature on NodeCert".into()))?;

        let sign_pk = cert.signing_public_key()?;
        let kem_pk = cert.kem_public_key()?;
        let key_fp = sign_pk.fingerprint_hex().to_owned();

        if crl.is_revoked(cert, &key_fp) {
            return Err(AuthError::CertRevoked(format!(
                "node `{}` (serial {}) is revoked at CRL rev {}",
                cert.payload.node_id, cert.payload.serial, crl_rev
            )));
        }

        let caller = VerifiedCaller::RemoteNode {
            node_id: cert.payload.node_id.clone(),
            key_fp,
            cert_serial: cert.payload.serial,
            role: cert.payload.role,
            tags: cert.payload.tags.clone(),
        };

        if let Ok(mut cache) = self.cache.write() {
            if cache.len() >= MAX_VERIFIER_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(
                (cert_hash, crl_rev),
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

/// Filesystem persistence for node keys, certs, Cluster CA, and CRL (`0600` on Unix).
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

    fn cluster_root_path(&self) -> PathBuf {
        self.dir.join("cluster_root.pub.json")
    }

    fn cluster_ca_path(&self) -> PathBuf {
        self.dir.join("cluster_ca.key.json")
    }

    fn crl_path(&self) -> PathBuf {
        self.dir.join("crl.json")
    }

    fn policy_path(&self) -> PathBuf {
        self.dir.join("policy.json")
    }

    pub fn has_cluster_ca(&self) -> bool {
        self.cluster_ca_path().is_file()
    }

    pub fn has_enrolled_identity(&self) -> bool {
        self.node_key_path().is_file()
            && self.node_cert_path().is_file()
            && self.cluster_root_path().is_file()
    }

    /// Load existing node private keys or generate and persist fresh ones (`0600`).
    pub fn load_or_create_node_identity(&self) -> Result<NodeIdentity, AuthError> {
        let path = self.node_key_path();
        if path.is_file() {
            let raw = fs::read_to_string(&path)
                .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
            let disk: NodeIdentityDisk = serde_json::from_str(&raw)
                .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))?;
            if disk.sign_alg != KeyAlg::MlDsa65 || disk.kem_alg != KeyAlg::MlKem768 {
                return Err(AuthError::Storage(
                    "unsupported key algorithms on disk".into(),
                ));
            }
            return Ok(NodeIdentity {
                signing: SigningKeypair::from_seed_b64(&disk.sign_seed_b64)?,
                kem: KemKeypair::from_seed_b64(&disk.kem_seed_b64)?,
            });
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

    pub fn save_enrolled_bundle(&self, bundle: &EnrolledBundle) -> Result<(), AuthError> {
        let root_json = serde_json::to_vec_pretty(&bundle.cluster_root)
            .map_err(|e| AuthError::Storage(format!("encode root: {e}")))?;
        let cert_json = serde_json::to_vec_pretty(&bundle.node_cert)
            .map_err(|e| AuthError::Storage(format!("encode cert: {e}")))?;
        let crl_json = serde_json::to_vec_pretty(&bundle.crl)
            .map_err(|e| AuthError::Storage(format!("encode crl: {e}")))?;
        write_atomic(&self.cluster_root_path(), &root_json, false)?;
        write_atomic(&self.node_cert_path(), &cert_json, false)?;
        write_atomic(&self.crl_path(), &crl_json, false)?;
        if let Some(ref pol) = bundle.policy {
            self.save_policy(pol)?;
        }
        Ok(())
    }

    pub fn load_node_cert(&self) -> Result<NodeCert, AuthError> {
        let path = self.node_cert_path();
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))
    }

    pub fn load_cluster_root(&self) -> Result<ClusterRootPub, AuthError> {
        let path = self.cluster_root_path();
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))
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

    pub fn save_cluster_ca(&self, ca: &ClusterCa) -> Result<(), AuthError> {
        let disk = ClusterCaDisk {
            version: 1,
            cluster_id: ca.cluster_id.clone(),
            root_seed_b64: ca.root_kp.seed_b64(),
            next_serial: ca.next_serial,
            issued: ca.issued.clone(),
            tickets: ca.tickets.clone(),
        };
        let ca_json = serde_json::to_vec_pretty(&disk)
            .map_err(|e| AuthError::Storage(format!("encode ca: {e}")))?;
        let root_json = serde_json::to_vec_pretty(&ca.root_pub)
            .map_err(|e| AuthError::Storage(format!("encode root pub: {e}")))?;
        write_atomic(&self.cluster_ca_path(), &ca_json, true)?;
        write_atomic(&self.cluster_root_path(), &root_json, false)?;
        self.save_crl(&ca.crl)?;
        if let Some(ref pol) = ca.policy {
            self.save_policy(pol)?;
        }
        Ok(())
    }

    pub fn load_cluster_ca(&self) -> Result<ClusterCa, AuthError> {
        let path = self.cluster_ca_path();
        let raw = fs::read_to_string(&path)
            .map_err(|e| AuthError::Storage(format!("read {}: {e}", path.display())))?;
        let disk: ClusterCaDisk = serde_json::from_str(&raw)
            .map_err(|e| AuthError::Storage(format!("parse {}: {e}", path.display())))?;
        let root_kp = SigningKeypair::from_seed_b64(&disk.root_seed_b64)?;
        let root_pub = ClusterRootPub {
            version: 1,
            cluster_id: disk.cluster_id.clone(),
            alg: KeyAlg::MlDsa65,
            root_pk_b64: root_kp.public_key().to_b64(),
            cluster_fp: root_kp.public_key().fingerprint_hex().to_owned(),
        };
        let crl = self.load_crl()?;
        crl.verify(&root_pub)?;
        let policy = match self.load_policy()? {
            Some(p) => {
                p.verify(&root_pub)?;
                Some(p)
            }
            None => None,
        };
        Ok(ClusterCa {
            cluster_id: disk.cluster_id,
            root_kp,
            root_pub,
            next_serial: disk.next_serial,
            issued: disk.issued,
            tickets: disk.tickets,
            crl,
            policy,
        })
    }

    /// Bootstrap a primary admin node (creates Cluster CA + local NodeIdentity + Admin NodeCert if absent).
    pub fn bootstrap_primary_admin(
        &self,
        node_id: &str,
        cluster_id: Option<&str>,
    ) -> Result<(ClusterCa, NodeIdentity, NodeCert), AuthError> {
        let identity = self.load_or_create_node_identity()?;
        if self.has_cluster_ca() && self.has_enrolled_identity() {
            let ca = self.load_cluster_ca()?;
            let cert = self.load_node_cert()?;
            return Ok((ca, identity, cert));
        }
        let cid = cluster_id
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("hive-{}", node_id.to_ascii_lowercase()));
        let mut ca = ClusterCa::generate(cid)?;
        let cert = ca.issue_node_cert(
            node_id.to_owned(),
            NodeRole::Admin,
            vec!["primary".into()],
            identity.signing.public_key(),
            identity.kem.public_key(),
            DEFAULT_CERT_TTL_SECS,
        )?;
        self.save_cluster_ca(&ca)?;
        self.save_enrolled_bundle(&EnrolledBundle {
            cluster_root: ca.root_pub().clone(),
            node_cert: cert.clone(),
            crl: ca.crl().clone(),
            policy: ca.policy().cloned(),
        })?;
        Ok((ca, identity, cert))
    }

    /// Load a ready-to-use `CertVerifier` (including any persisted `SignedPolicy`) from disk.
    pub fn load_verifier(&self) -> Result<CertVerifier, AuthError> {
        let root = self.load_cluster_root()?;
        let crl = self.load_crl()?;
        let verifier = CertVerifier::new(root, crl)?;
        if let Ok(Some(pol)) = self.load_policy() {
            let _ = verifier.update_policy(pol);
        }
        Ok(verifier)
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

    #[test]
    fn ca_enroll_verify_cache_and_revoke_lifecycle() {
        let mut ca = ClusterCa::generate("test-cluster").unwrap();
        let seed_id = NodeIdentity::generate();
        let worker_id = NodeIdentity::generate();

        // Issue single-use worker ticket
        let ticket = ca
            .issue_ticket(
                "100.64.0.1:19001",
                seed_id.kem.public_key(),
                NodeRole::Worker,
                vec!["gpu".into()],
                600,
                1,
            )
            .unwrap();
        let encoded = ticket.encode_token().unwrap();
        assert!(EnrollmentTicket::is_ticket_string(&encoded));
        assert!(
            encoded.len() < 320,
            "ticket should stay compact for easy copy-paste, got {} chars",
            encoded.len()
        );
        let decoded = EnrollmentTicket::decode_token(&encoded).unwrap();
        assert_eq!(decoded, ticket);

        // Worker builds encrypted enroll request; CA processes it
        let req = build_enroll_request(&decoded, "win-gpu", &worker_id).unwrap();
        let (resp, issued_cert) = ca.process_enroll_request(&req, &seed_id.kem).unwrap();
        assert_eq!(issued_cert.payload.node_id, "win-gpu");
        assert_eq!(issued_cert.payload.role, NodeRole::Worker);

        // Ticket replay MUST be rejected (max_uses = 1)
        let replay = ca.process_enroll_request(&req, &seed_id.kem);
        assert!(matches!(replay, Err(AuthError::TicketRejected(_))));

        // Worker decrypts and verifies bundle against pinned ticket cluster_fp
        let bundle = open_enroll_response(&resp, &worker_id, &decoded).unwrap();
        assert_eq!(bundle.node_cert, issued_cert);

        // Verifier validates cert (cold + warm cache hit)
        let verifier = CertVerifier::new(bundle.cluster_root, bundle.crl).unwrap();
        let now = now_unix_secs();
        let v1 = verifier.verify_cert(&issued_cert, now).unwrap();
        let v2 = verifier.verify_cert(&issued_cert, now).unwrap();
        assert_eq!(v1.caller, v2.caller);

        // Tampered cert MUST be rejected
        let mut tampered = issued_cert.clone();
        tampered.payload.role = NodeRole::Admin;
        assert!(matches!(
            verifier.verify_cert(&tampered, now),
            Err(AuthError::CertRejected(_))
        ));

        // Expired cert MUST be rejected
        assert!(matches!(
            verifier.verify_cert(&issued_cert, issued_cert.payload.expires_at + 1000),
            Err(AuthError::CertRejected(_))
        ));

        // Revoke worker -> CRL rev advances -> previously cached cert MUST now be rejected!
        let crl2 = ca.revoke_node("win-gpu").unwrap();
        assert_eq!(crl2.payload.rev, 2);
        assert!(verifier.update_crl(crl2).unwrap());
        assert!(matches!(
            verifier.verify_cert(&issued_cert, now),
            Err(AuthError::CertRevoked(_))
        ));
    }

    #[test]
    fn mitm_wrong_cluster_root_rejected_by_pinned_ticket() {
        let mut real_ca = ClusterCa::generate("real").unwrap();
        let mut evil_ca = ClusterCa::generate("evil").unwrap();
        let seed_id = NodeIdentity::generate();
        let worker_id = NodeIdentity::generate();

        let real_ticket = real_ca
            .issue_ticket(
                "100.64.0.1:19001",
                seed_id.kem.public_key(),
                NodeRole::Worker,
                vec![],
                600,
                1,
            )
            .unwrap();

        // Evil server encrypts a bundle signed by evil_ca to worker_id's KEM key
        let evil_cert = evil_ca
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
            cluster_root: evil_ca.root_pub().clone(),
            node_cert: evil_cert,
            crl: evil_ca.crl().clone(),
            policy: None,
        };
        let bytes = serde_json::to_vec(&evil_bundle).unwrap();
        let (ct, ss) = worker_id.kem.public_key().encapsulate();
        let sec = real_ticket.secret_bytes().unwrap();
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&ss);
        combined[32..].copy_from_slice(&sec);
        let mut key = [0u8; 32];
        hkdf_sha256(&combined, &ct, b"anix-enroll-resp-v2", &mut key).unwrap();
        let nonce = random_bytes::<12>();
        let enc = aead_seal(&key, &nonce, b"anix-enroll-resp-v2", &bytes).unwrap();
        let fake_resp = EnrollResponse {
            version: 2,
            kem_ct_b64: b64_encode(&ct),
            nonce_b64: b64_encode(&nonce),
            ciphertext_b64: b64_encode(&enc),
        };

        let res = open_enroll_response(&fake_resp, &worker_id, &real_ticket);
        assert!(matches!(res, Err(AuthError::CertRejected(_))));
    }

    #[test]
    fn identity_store_bootstrap_and_reload() {
        let dir = std::env::temp_dir().join(format!(
            "hive-auth-test-{}",
            crate::crypto::hex_encode(&random_bytes::<8>())
        ));
        let store = IdentityStore::new(&dir);
        let (ca, id, cert) = store.bootstrap_primary_admin("mac-admin", None).unwrap();
        assert_eq!(cert.payload.role, NodeRole::Admin);

        let ca2 = store.load_cluster_ca().unwrap();
        let id2 = store.load_or_create_node_identity().unwrap();
        let cert2 = store.load_node_cert().unwrap();
        assert_eq!(ca.root_pub(), ca2.root_pub());
        assert_eq!(id.signing.public_key(), id2.signing.public_key());
        assert_eq!(cert, cert2);

        let _ = fs::remove_dir_all(&dir);
    }
}
