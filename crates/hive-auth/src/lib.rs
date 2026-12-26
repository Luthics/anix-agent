//! Pure-Rust Post-Quantum Authentication, Authorization, and Encrypted Transport for Anix Hive & WebUI.
//!
//! Cryptographic suite (zero Ed25519, zero C/CMake dependencies):
//! - Identity & Signatures: **ML-DSA-65** (FIPS 204)
//! - Key Exchange / KEM: **ML-KEM-768** (FIPS 203)
//! - Authenticated Encryption: **ChaCha20-Poly1305** (RFC 8439)
//! - Key Derivation / Hashing: **HKDF-SHA256** / **SHA-256**

pub mod acl;
pub mod cert;
pub mod crypto;
pub mod principal;
pub mod relay_e2e;
pub mod transport;
pub mod web_auth;

pub use acl::{AclDecision, AclEngine, AclRule, Action, NodeTarget, VerifiedCaller};
pub use principal::{
    DEFAULT_PROXY_MAX_SKEW_SECS, HEADER_PROXY_PRINCIPAL, HEADER_PROXY_PRINCIPAL_SIG,
    MAX_PRINCIPAL_CLAIM_BYTES, Principal, ProxyPrincipalClaim, TRUST_DOMAIN_FEDERATED,
    TRUST_DOMAIN_LOCAL, hmac_sha256, sign_proxy_principal, verify_proxy_principal,
};
pub use cert::{
    AdminAuthority, AdminLedger, AdminMember, CertVerifier, CrlPayload, EnrollOutcome,
    EnrollRequest, EnrollResponse, EnrolledBundle, EnrollmentTicket, IdentityStore,
    IssuedCertRecord, NodeCert, NodeCertPayload, NodeIdentity, NodeRole, PolicyPayload,
    RevokeOutcome, SignedCrl, SignedPolicy, SignedTrustRing, TicketPayload, TrustChain,
    TrustRingPayload, decode_enrollment_ticket, default_identity_dir, encode_enrollment_ticket,
    is_enrollment_ticket, now_unix_secs,
};
pub use crypto::{
    AuthError, KemKeypair, KemPublicKey, KeyAlg, SigningKeypair, SigningPublicKey, aead_open,
    aead_seal, ct_eq, hkdf_sha256, random_bytes, sha256, sha256_hex, short_fp,
};
pub use relay_e2e::{
    RelayChallenge, RelayRegisterProof, RelaySealedEnvelope, RelaySessionCache,
    create_relay_register_proof, verify_relay_register_proof,
};
pub use transport::{
    APQT_PREFACE, PqClientPool, PqHandshakeResult, PqServerConfig, PqSyncStream, accept_pq_sync,
    connect_pq_sync,
};
#[cfg(feature = "tokio")]
pub use transport::{AsyncPqStream, accept_pq_async, connect_pq_async};
pub use web_auth::{
    OneTimeLoginTicket, PairingChallengeView, PairingStatus, SESSION_COOKIE_NAME, WebAuthManager,
    WebSessionRecord, extract_cookie,
};
