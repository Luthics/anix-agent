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
const MAX_INBOUND_PER_PEER: usize = 4;
const REPLAY_WINDOW_SIZE: u64 = 64;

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
pub type RelayRegisterProof = hive_wire::relay::RelayRegisterProof<NodeCert>;

/// Optional key-establishment header included only on the FIRST packet of a pairwise E2E session
/// (or after hourly rekey / peer restart).
pub type RelaySessionInit = hive_wire::relay::RelaySessionInit<NodeCert>;

/// E2E encrypted payload forwarded opaquely by a blind Relay server.
pub type RelaySealedEnvelope = hive_wire::relay::RelaySealedEnvelope<NodeCert>;

/// Sign a [`RelayChallenge`] nonce to construct an authenticated [`RelayRegisterProof`].
pub fn create_relay_register_proof(
    identity: &NodeIdentity,
    cert: &NodeCert,
    challenge_nonce_b64: &str,
) -> RelayRegisterProof {
    let msg = format!("{challenge_nonce_b64}\n{}", cert.payload.node_id);
    let sig_b64 = identity
        .signing
        .sign_domain_b64(DOMAIN_RELAY_CHALLENGE, msg.as_bytes());
    RelayRegisterProof {
        cert: cert.clone(),
        sig_b64,
    }
}

/// Verify a [`RelayRegisterProof`] against the challenge nonce.
///
/// If `verifier` is `Some` (cluster-aware relay), ALSO verifies CA signature & CRL.
/// If `verifier` is `None` (multi-tenant blind public relay), verifies self-consistent
/// `ML-DSA-65` key ownership binding `node_id` to `cert`.
pub fn verify_relay_register_proof(
    proof: &RelayRegisterProof,
    challenge_nonce_b64: &str,
    verifier: Option<&CertVerifier>,
) -> Result<String, AuthError> {
    let sign_pk = if let Some(ver) = verifier {
        ver.verify_cert(&proof.cert, now_unix_secs())?.sign_pk
    } else {
        proof.cert.signing_public_key()?
    };
    let msg = format!("{challenge_nonce_b64}\n{}", proof.cert.payload.node_id);
    sign_pk.verify_domain_b64(DOMAIN_RELAY_CHALLENGE, msg.as_bytes(), &proof.sig_b64)?;
    Ok(proof.cert.payload.node_id.clone())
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
    last_used: Instant,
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
    peer_node: String,
    #[zeroize(skip)]
    issuer: String,
    sym_key: [u8; 32],
    highest_seq: u64,
    replay_mask: u64,
    #[zeroize(skip)]
    caller: VerifiedCaller,
    #[zeroize(skip)]
    created_at: Instant,
    #[zeroize(skip)]
    last_used: Instant,
}

impl InboundSession {
    fn check_replay(&self, seq: u64) -> bool {
        if seq == 0 {
            return false;
        }
        if self.highest_seq == 0 || seq > self.highest_seq {
            return true;
        }
        let delta = self.highest_seq - seq;
        if delta >= REPLAY_WINDOW_SIZE {
            return false;
        }
        (self.replay_mask & (1u64 << delta)) == 0
    }

    fn record_seq(&mut self, seq: u64) {
        if self.highest_seq == 0 {
            self.highest_seq = seq;
            self.replay_mask = 1;
            return;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            self.replay_mask = if shift >= REPLAY_WINDOW_SIZE {
                1
            } else {
                (self.replay_mask << shift) | 1
            };
            self.highest_seq = seq;
        } else {
            let delta = self.highest_seq - seq;
            if delta < REPLAY_WINDOW_SIZE {
                self.replay_mask |= 1u64 << delta;
            }
        }
    }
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

    /// Invalidate both outbound and inbound E2E sessions for a single peer (e.g. after that peer
    /// restarts/reconnects to the Relay with a new connection epoch, or fails over to another slot).
    pub fn invalidate_peer(&self, peer_node: &str) {
        if let Ok(mut g) = self.outbound.lock() {
            g.remove(peer_node);
        }
        if let Ok(mut g) = self.inbound.lock() {
            g.retain(|_, s| s.peer_node != peer_node);
        }
    }

    /// Invalidate only the cached outbound E2E session for a single peer (e.g. on `RekeyRequest`
    /// from that peer, without disrupting any in-flight inbound traffic from it).
    pub fn invalidate_outbound_peer(&self, peer_node: &str) {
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
            let now = Instant::now();
            guard.retain(|_, s| now.saturating_duration_since(s.created_at) < SESSION_TTL);
            while guard.len() >= MAX_CACHED_SESSIONS {
                let Some(lru_key) = guard
                    .iter()
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.remove(&lru_key);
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
                    created_at: now,
                    last_used: now,
                    peer_cert_hash,
                    pending_init: Some(init),
                },
            );
        }

        let sess = guard.get_mut(&peer_node).expect("session just inserted");
        sess.last_used = Instant::now();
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

            let now = Instant::now();
            guard.retain(|_, s| now.saturating_duration_since(s.created_at) < SESSION_TTL);
            // Enforce per-peer inbound cap so one noisy/rekeying peer can never evict others.
            while guard.values().filter(|s| s.peer_node == from_node).count()
                >= MAX_INBOUND_PER_PEER
            {
                let Some(oldest_peer_key) = guard
                    .iter()
                    .filter(|(_, s)| s.peer_node == from_node)
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.remove(&oldest_peer_key);
            }
            while guard.len() >= MAX_CACHED_SESSIONS {
                let Some(lru_key) = guard
                    .iter()
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.remove(&lru_key);
            }
            guard.insert(
                sealed.key_id.clone(),
                InboundSession {
                    peer_node: from_node.to_owned(),
                    issuer: init.sender_cert.payload.issuer_key_fp.clone(),
                    sym_key,
                    highest_seq: 0,
                    replay_mask: 0,
                    caller: verified_sender.caller,
                    created_at: now,
                    last_used: now,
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
        if !sess.check_replay(sealed.seq) {
            return Err(AuthError::Crypto(format!(
                "relay E2E replay detected: seq {} (highest {})",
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
        sess.record_seq(sealed.seq);
        sess.last_used = Instant::now();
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
        let proof = create_relay_register_proof(&id_a, &cert_a, &ch.nonce_b64);
        assert_eq!(
            verify_relay_register_proof(&proof, &ch.nonce_b64, Some(&verifier)).unwrap(),
            "mac-a"
        );
        assert!(verify_relay_register_proof(&proof, "wrong-nonce", Some(&verifier)).is_err());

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

    #[test]
    fn sliding_window_accepts_reordered_frames_and_rejects_replays() {
        let dir = std::env::temp_dir().join(format!(
            "hive-relay-window-test-{}",
            crate::crypto::hex_encode(&random_bytes::<8>())
        ));
        let store = IdentityStore::new(&dir);
        let (mut auth, id_a, cert_a) = store
            .bootstrap_or_load_admin("mac-a", Some("relay-window"))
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
        let cache_a = RelaySessionCache::new();
        let cache_b = RelaySessionCache::new();

        let e1 = cache_a
            .seal_for(&id_a, &cert_a, &cert_b, &verifier, b"m1")
            .unwrap();
        let e2 = cache_a
            .seal_for(&id_a, &cert_a, &cert_b, &verifier, b"m2")
            .unwrap();
        let e3 = cache_a
            .seal_for(&id_a, &cert_a, &cert_b, &verifier, b"m3")
            .unwrap();

        // Deliver e1 (init), then e3 before e2 (reordered within 64-frame window).
        assert_eq!(
            cache_b
                .open_from(&id_b, "win-b", "mac-a", &e1, &verifier)
                .unwrap()
                .0,
            b"m1"
        );
        assert_eq!(
            cache_b
                .open_from(&id_b, "win-b", "mac-a", &e3, &verifier)
                .unwrap()
                .0,
            b"m3"
        );
        assert_eq!(
            cache_b
                .open_from(&id_b, "win-b", "mac-a", &e2, &verifier)
                .unwrap()
                .0,
            b"m2"
        );
        // Duplicate e2 must still be rejected.
        assert!(
            cache_b
                .open_from(&id_b, "win-b", "mac-a", &e2, &verifier)
                .is_err()
        );

        // Per-peer inbound cap evicts only that peer's oldest key_id without wiping cache.
        for i in 0..(MAX_INBOUND_PER_PEER + 3) {
            cache_a.invalidate_outbound_peer("win-b");
            let env = cache_a
                .seal_for(
                    &id_a,
                    &cert_a,
                    &cert_b,
                    &verifier,
                    format!("r{i}").as_bytes(),
                )
                .unwrap();
            cache_b
                .open_from(&id_b, "win-b", "mac-a", &env, &verifier)
                .unwrap();
        }
        assert_eq!(cache_b.inbound.lock().unwrap().len(), MAX_INBOUND_PER_PEER);

        // Full `invalidate_peer` clears both outbound & inbound for that peer.
        let r = cache_b
            .seal_for(&id_b, &cert_b, &cert_a, &verifier, b"back")
            .unwrap();
        cache_a
            .open_from(&id_a, "mac-a", "win-b", &r, &verifier)
            .unwrap();
        cache_b.invalidate_peer("mac-a");
        assert!(cache_b.outbound.lock().unwrap().is_empty());
        assert!(cache_b.inbound.lock().unwrap().is_empty());
    }
}
