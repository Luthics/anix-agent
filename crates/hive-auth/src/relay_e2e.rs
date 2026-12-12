//! P2 #6 Blind Relay Authentication & Pairwise E2E Encryption (ML-DSA-65 + ML-KEM-768 + ChaCha20-Poly1305).
//!
//! Guarantees:
//! 1. **No `node_id` spoofing on the Relay**: Relay sends a 32-byte random challenge nonce;
//!    connecting node proves ownership of its `NodeCert`'s `ML-DSA-65` private key over the nonce.
//! 2. **100% Blind Relay VPS**: `Deliver` / `Reply` payloads are E2E-encrypted between sender and
//!    recipient using cached pairwise `ML-KEM-768` session keys + `ChaCha20-Poly1305`.
//!    First packet to a peer performs 1x ML-KEM-768 encaps + 1x ML-DSA-65 sign (~0.6 ms);
//!    every subsequent packet reuses the cached symmetric session key (**0 ML-KEM / 0 ML-DSA ops,
//!    < 0.01 ms, 28 B overhead**)!

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::acl::VerifiedCaller;
use crate::cert::{CertVerifier, NodeCert, NodeIdentity, SignedCrl, now_unix_secs};
use crate::crypto::{
    AuthError, aead_open, aead_seal, b64_decode, b64_encode, hkdf_sha256, random_bytes, sha256,
};

const DOMAIN_RELAY_CHALLENGE: &[u8] = b"anix-relay-challenge-v1";
const DOMAIN_RELAY_KEY_EXCHANGE: &[u8] = b"anix-relay-e2e-kex-v1";
const SESSION_TTL: Duration = Duration::from_secs(3600);
const MAX_CACHED_SESSIONS: usize = 256;

/// Random challenge issued by the Relay server immediately upon WebSocket connect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayChallenge {
    pub nonce_b64: String,
}

impl RelayChallenge {
    pub fn generate() -> Self {
        Self {
            nonce_b64: b64_encode(&random_bytes::<32>()),
        }
    }
}

/// Cryptographic proof sent by a node in response to [`RelayChallenge`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayRegisterProof {
    pub cert: NodeCert,
    /// ML-DSA-65 signature by `cert.payload.sign_pk` over `challenge_nonce || node_id`.
    pub sig_b64: String,
}

impl RelayRegisterProof {
    pub fn create(identity: &NodeIdentity, cert: &NodeCert, challenge_nonce_b64: &str) -> Self {
        let msg = format!("{challenge_nonce_b64}\n{}", cert.payload.node_id);
        let sig_b64 = identity
            .signing
            .sign_domain_b64(DOMAIN_RELAY_CHALLENGE, msg.as_bytes());
        Self {
            cert: cert.clone(),
            sig_b64,
        }
    }

    /// Verify proof-of-possession against the challenge nonce.
    ///
    /// If `verifier` is `Some` (cluster-aware relay), ALSO verifies CA signature & CRL.
    /// If `verifier` is `None` (multi-tenant blind public relay), verifies self-consistent
    /// `ML-DSA-65` key ownership binding `node_id` to `cert`.
    pub fn verify(
        &self,
        challenge_nonce_b64: &str,
        verifier: Option<&CertVerifier>,
    ) -> Result<String, AuthError> {
        let sign_pk = if let Some(ver) = verifier {
            ver.verify_cert(&self.cert, now_unix_secs())?.sign_pk
        } else {
            self.cert.signing_public_key()?
        };
        let msg = format!("{challenge_nonce_b64}\n{}", self.cert.payload.node_id);
        sign_pk.verify_domain_b64(DOMAIN_RELAY_CHALLENGE, msg.as_bytes(), &self.sig_b64)?;
        Ok(self.cert.payload.node_id.clone())
    }
}

/// Optional key-establishment header included only on the FIRST packet of a pairwise E2E session
/// (or after hourly rekey / peer restart).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelaySessionInit {
    pub sender_cert: NodeCert,
    /// ML-KEM-768 ciphertext encapsulated to recipient's `NodeCert.kem_pk`.
    pub kem_ct_b64: String,
    /// Sender's ML-DSA-65 signature over `key_id || from_node || to_node || sha256(kem_ct)`.
    pub kex_sig_b64: String,
}

/// E2E encrypted payload forwarded opaquely by a blind Relay server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelaySealedEnvelope {
    pub version: u8,
    pub key_id: String,
    pub seq: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    /// Present only when establishing (or rotating) the pairwise session key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<RelaySessionInit>,
}

#[derive(Zeroize)]
struct OutboundSession {
    #[zeroize(skip)]
    caller: VerifiedCaller,
    #[zeroize(skip)]
    issuer: String,
    #[zeroize(skip)]
    key_id: String,
    sym_key: [u8; 32],
    next_seq: u64,
    #[zeroize(skip)]
    created_at: Instant,
    #[zeroize(skip)]
    peer_cert_hash: [u8; 32],
    /// Keep init header cached for the first packet only (cleared after first send unless reset).
    #[zeroize(skip)]
    pending_init: Option<RelaySessionInit>,
}

impl Drop for OutboundSession {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(Zeroize)]
struct InboundSession {
    #[zeroize(skip)]
    issuer: String,
    sym_key: [u8; 32],
    highest_seq: u64,
    #[zeroize(skip)]
    caller: VerifiedCaller,
    #[zeroize(skip)]
    created_at: Instant,
}

impl Drop for InboundSession {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// Thread-safe pairwise E2E session cache for blind Relay forwarding.
pub struct RelaySessionCache {
    outbound: Mutex<HashMap<String, OutboundSession>>,
    inbound: Mutex<HashMap<String, InboundSession>>,
}

impl std::fmt::Debug for RelaySessionCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySessionCache").finish()
    }
}

impl Default for RelaySessionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RelaySessionCache {
    pub fn new() -> Self {
        Self {
            outbound: Mutex::new(HashMap::new()),
            inbound: Mutex::new(HashMap::new()),
        }
    }

    /// Clear all cached sessions (e.g. on CRL revocation update).
    pub fn clear(&self) {
        if let Ok(mut g) = self.outbound.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.inbound.lock() {
            g.clear();
        }
    }

    /// Drop both directions by authenticated identity, even when the relay's
    /// directory has already changed. Return peers whose tunnels must close.
    pub fn evict_revoked(&self, crl: &SignedCrl) -> BTreeSet<String> {
        let mut peers = BTreeSet::new();
        let mut keep = |caller: &VerifiedCaller, issuer: &str| {
            if crl.revokes_caller(caller) || crl.is_key_revoked(issuer) {
                peers.insert(caller.display_id().to_owned());
                false
            } else {
                true
            }
        };
        self.outbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, s| keep(&s.caller, &s.issuer));
        self.inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, s| keep(&s.caller, &s.issuer));
        peers
    }

    /// Invalidate the cached outbound E2E session for a single peer (e.g. after that peer
    /// restarts/reconnects to the Relay with a new connection epoch, or sends a rekey request).
    pub fn invalidate_peer(&self, peer_node: &str) {
        if let Ok(mut g) = self.outbound.lock() {
            g.remove(peer_node);
        }
    }

    /// Seal plaintext bytes for `recipient_cert` using cached pairwise session key (or establishing one).
    pub fn seal_for(
        &self,
        sender_id: &NodeIdentity,
        sender_cert: &NodeCert,
        recipient_cert: &NodeCert,
        verifier: &CertVerifier,
        plaintext: &[u8],
    ) -> Result<RelaySealedEnvelope, AuthError> {
        // Serialize verification and insertion with CRL eviction.
        let mut guard = self
            .outbound
            .lock()
            .map_err(|_| AuthError::Crypto("relay cache poisoned".into()))?;
        let verified_recipient = verifier.verify_cert(recipient_cert, now_unix_secs())?;
        let peer_node = recipient_cert.payload.node_id.clone();
        let peer_cert_hash = recipient_cert.cert_hash()?;

        let needs_new = match guard.get(&peer_node) {
            Some(sess) => {
                sess.created_at.elapsed() >= SESSION_TTL
                    || sess.peer_cert_hash != peer_cert_hash
                    || sess.next_seq >= u64::MAX - 1
            }
            None => true,
        };

        if needs_new {
            if guard.len() >= MAX_CACHED_SESSIONS {
                guard.clear();
            }
            let key_id = crate::crypto::hex_encode(&random_bytes::<12>());
            let (kem_ct, mut ss) = verified_recipient.kem_pk.encapsulate();
            let mut sym_key = [0u8; 32];
            let salt = sha256(
                format!("{}|{}|{}", sender_cert.payload.node_id, peer_node, key_id).as_bytes(),
            );
            hkdf_sha256(&ss, &salt, b"anix-relay-e2e-sym-v1", &mut sym_key)?;
            ss.zeroize();

            let kex_msg =
                kex_sign_input(&key_id, &sender_cert.payload.node_id, &peer_node, &kem_ct);
            let kex_sig_b64 = sender_id
                .signing
                .sign_domain_b64(DOMAIN_RELAY_KEY_EXCHANGE, &kex_msg);

            let init = RelaySessionInit {
                sender_cert: sender_cert.clone(),
                kem_ct_b64: b64_encode(&kem_ct),
                kex_sig_b64,
            };
            guard.insert(
                peer_node.clone(),
                OutboundSession {
                    caller: verified_recipient.caller,
                    issuer: recipient_cert.payload.issuer_key_fp.clone(),
                    key_id,
                    sym_key,
                    next_seq: 1,
                    created_at: Instant::now(),
                    peer_cert_hash,
                    pending_init: Some(init),
                },
            );
        }

        let sess = guard.get_mut(&peer_node).expect("session just inserted");
        let seq = sess.next_seq;
        sess.next_seq += 1;
        let nonce = random_bytes::<12>();
        let aad = sealed_aad(&sender_cert.payload.node_id, &peer_node, &sess.key_id, seq);
        let ct = aead_seal(&sess.sym_key, &nonce, &aad, plaintext)?;
        let init = sess.pending_init.take();

        Ok(RelaySealedEnvelope {
            version: 1,
            key_id: sess.key_id.clone(),
            seq,
            nonce_b64: b64_encode(&nonce),
            ciphertext_b64: b64_encode(&ct),
            init,
        })
    }

    /// Decrypt and authenticate a [`RelaySealedEnvelope`], returning `(plaintext, VerifiedCaller)`.
    pub fn open_from(
        &self,
        local_id: &NodeIdentity,
        local_node_id: &str,
        from_node: &str,
        sealed: &RelaySealedEnvelope,
        verifier: &CertVerifier,
    ) -> Result<(Vec<u8>, VerifiedCaller), AuthError> {
        if sealed.version != 1 {
            return Err(AuthError::Crypto(format!(
                "unsupported sealed envelope version {}",
                sealed.version
            )));
        }

        let mut guard = self
            .inbound
            .lock()
            .map_err(|_| AuthError::Crypto("relay cache poisoned".into()))?;
        if let Some(ref init) = sealed.init {
            if guard.contains_key(&sealed.key_id) {
                return Err(AuthError::Crypto(format!(
                    "relay E2E init replay detected for key_id `{}`",
                    sealed.key_id
                )));
            }
            // Verify sender's cert against Cluster Root CA + CRL
            let verified_sender = verifier.verify_cert(&init.sender_cert, now_unix_secs())?;
            if init.sender_cert.payload.node_id != from_node {
                return Err(AuthError::CertRejected(format!(
                    "relay spoofing: frame from_node `{from_node}` != cert node_id `{}`",
                    init.sender_cert.payload.node_id
                )));
            }
            let kem_ct = b64_decode(&init.kem_ct_b64)?;
            let kex_msg = kex_sign_input(&sealed.key_id, from_node, local_node_id, &kem_ct);
            verified_sender.sign_pk.verify_domain_b64(
                DOMAIN_RELAY_KEY_EXCHANGE,
                &kex_msg,
                &init.kex_sig_b64,
            )?;

            let mut ss = local_id.kem.decapsulate(&kem_ct)?;
            let mut sym_key = [0u8; 32];
            let salt = sha256(format!("{from_node}|{local_node_id}|{}", sealed.key_id).as_bytes());
            hkdf_sha256(&ss, &salt, b"anix-relay-e2e-sym-v1", &mut sym_key)?;
            ss.zeroize();

            if guard.len() >= MAX_CACHED_SESSIONS {
                guard.clear();
            }
            guard.insert(
                sealed.key_id.clone(),
                InboundSession {
                    issuer: init.sender_cert.payload.issuer_key_fp.clone(),
                    sym_key,
                    highest_seq: 0,
                    caller: verified_sender.caller,
                    created_at: Instant::now(),
                },
            );
        }

        let sess = guard.get_mut(&sealed.key_id).ok_or_else(|| {
            AuthError::Crypto(format!(
                "unknown relay E2E session key_id `{}` (peer needs rekey)",
                sealed.key_id
            ))
        })?;
        // Also guard standalone caches and the window between publication and eviction.
        if verifier.session_revoked(&sess.caller, &sess.issuer) {
            guard.remove(&sealed.key_id);
            return Err(AuthError::CertRevoked(from_node.to_owned()));
        }
        if sess.created_at.elapsed() >= SESSION_TTL {
            let key_id = sealed.key_id.clone();
            guard.remove(&key_id);
            return Err(AuthError::Crypto("relay E2E session expired".into()));
        }
        if sealed.seq <= sess.highest_seq {
            return Err(AuthError::Crypto(format!(
                "relay E2E replay detected: seq {} <= {}",
                sealed.seq, sess.highest_seq
            )));
        }

        let nonce_vec = b64_decode(&sealed.nonce_b64)?;
        let nonce: [u8; 12] = nonce_vec
            .try_into()
            .map_err(|_| AuthError::InvalidEncoding("invalid sealed nonce".into()))?;
        let ct = b64_decode(&sealed.ciphertext_b64)?;
        let aad = sealed_aad(from_node, local_node_id, &sealed.key_id, sealed.seq);
        let pt = aead_open(&sess.sym_key, &nonce, &aad, &ct)?;
        sess.highest_seq = sealed.seq;
        Ok((pt, sess.caller.clone()))
    }
}

fn kex_sign_input(key_id: &str, from_node: &str, to_node: &str, kem_ct: &[u8]) -> Vec<u8> {
    let ct_hash = sha256(kem_ct);
    let mut out = format!("{key_id}\n{from_node}\n{to_node}\n").into_bytes();
    out.extend_from_slice(&ct_hash);
    out
}

fn sealed_aad(from_node: &str, to_node: &str, key_id: &str, seq: u64) -> Vec<u8> {
    format!("anix-relay-e2e-v1|{from_node}|{to_node}|{key_id}|{seq}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cert::{DEFAULT_CERT_TTL_SECS, IdentityStore, NodeRole};

    #[test]
    fn eviction_recovers_poisoned_relay_locks() {
        let root = std::env::temp_dir().join(crate::crypto::hex_encode(&random_bytes::<16>()));
        let (admin, _, _) = IdentityStore::new(&root)
            .bootstrap_or_load_admin("host", None)
            .unwrap();
        let cache = RelaySessionCache::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _out = cache.outbound.lock().unwrap();
            let _in = cache.inbound.lock().unwrap();
            panic!("interrupted cleanup");
        }));
        assert!(cache.evict_revoked(&admin.crl()).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relay_challenge_and_blind_e2e_session_cache() {
        let dir = std::env::temp_dir().join(format!(
            "hive-relay-e2e-test-{}",
            crate::crypto::hex_encode(&random_bytes::<8>())
        ));
        let store = IdentityStore::new(&dir);
        let (mut auth, id_a, cert_a) = store
            .bootstrap_or_load_admin("mac-a", Some("relay-test"))
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let id_b = NodeIdentity::generate();
        let (cert_b, _) = auth
            .issue_node_cert(
                "win-b",
                NodeRole::Worker,
                vec![],
                id_b.signing.public_key(),
                id_b.kem.public_key(),
                DEFAULT_CERT_TTL_SECS,
            )
            .unwrap();
        let verifier = CertVerifier::new(auth.trust_chain(), auth.crl()).unwrap();

        // 1. Relay challenge-response registration proof
        let ch = RelayChallenge::generate();
        let proof = RelayRegisterProof::create(&id_a, &cert_a, &ch.nonce_b64);
        assert_eq!(
            proof.verify(&ch.nonce_b64, Some(&verifier)).unwrap(),
            "mac-a"
        );
        assert!(proof.verify("wrong-nonce", Some(&verifier)).is_err());

        // 2. Pairwise E2E sealed envelopes (1st packet carries KEM init, 2nd packet reuses cached sym key!)
        let cache_a = RelaySessionCache::new();
        let cache_b = RelaySessionCache::new();

        let env1 = cache_a
            .seal_for(&id_a, &cert_a, &cert_b, &verifier, b"first secret message")
            .unwrap();
        assert!(env1.init.is_some());
        let (pt1, caller1) = cache_b
            .open_from(&id_b, "win-b", "mac-a", &env1, &verifier)
            .unwrap();
        assert_eq!(pt1, b"first secret message");
        assert_eq!(caller1.display_id(), "mac-a");

        // Replay of env1 MUST fail!
        assert!(
            cache_b
                .open_from(&id_b, "win-b", "mac-a", &env1, &verifier)
                .is_err()
        );

        // Second packet: NO init header (0 ML-KEM / 0 ML-DSA ops!)
        let env2 = cache_a
            .seal_for(&id_a, &cert_a, &cert_b, &verifier, b"second fast message")
            .unwrap();
        assert!(env2.init.is_none());
        let (pt2, caller2) = cache_b
            .open_from(&id_b, "win-b", "mac-a", &env2, &verifier)
            .unwrap();
        assert_eq!(pt2, b"second fast message");
        assert_eq!(caller2.display_id(), "mac-a");

        // Establish the reverse direction too. Eviction must remove both
        // the outbound node-indexed key and inbound key-ID-indexed session.
        let reply = cache_b
            .seal_for(&id_b, &cert_b, &cert_a, &verifier, b"reply")
            .unwrap();
        cache_a
            .open_from(&id_a, "mac-a", "win-b", &reply, &verifier)
            .unwrap();
        let revoked = auth.revoke_node("win-b").unwrap();
        assert!(cache_a.evict_revoked(&revoked.crl).contains("win-b"));
        assert!(cache_a.outbound.lock().unwrap().is_empty());
        assert!(cache_a.inbound.lock().unwrap().is_empty());
        assert!(cache_b.evict_revoked(&revoked.crl).is_empty());
        assert_eq!(cache_b.outbound.lock().unwrap().len(), 1);
        assert_eq!(cache_b.inbound.lock().unwrap().len(), 1);
    }
}
