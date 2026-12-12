//! Opt-in owner approval for an engine's shell prompts. Subscribe once per engine,
//! send challenges only over an authenticated sealed HITL channel, and pass the
//! command returned by `verify_and_consume` straight to that engine's
//! `execute_command`. The engine's one-shot queue arbitrates races with local UIs.
//!
//! Only explicitly registered keys and revocations survive restart with `open`.
//! Outstanding challenges are always process-local. Never register an incoming
//! key merely because the peer has authenticated to the transport.
//!
//! For the embedded daemon set `ANIX_HITL_DEVICE` to the exact node ID and
//! `ANIX_HITL_STORE` to a local file provisioned with [HitlApprovalBridge::open]
//! and [HitlApprovalBridge::register_owner]. Use a separate store per device.
//! The daemon loads it once at startup. Only the owning process should update
//! it. The device also needs the Hive `hitl:resolve` ACL and a PQ relay.
//! Challenges expire after 120 seconds in the daemon. Failures leave local
//! approval available and never grant a persistent exception.

mod delivery;
mod store;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hive_wire::hitl::{
    HitlApprovalChallenge, HitlDecision, HitlPairingRegistration, HitlSignedReceipt,
};
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::broadcast;
use workbench_core::approve::ApprovalRequestWire;
use workbench_proto::{ApprovalDecision, ApprovalSummary, ClientCommand, ServerEvent};

use crate::WorkbenchEngine;

pub type OwnerKeyId = [u8; 32];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HitlError {
    #[error("owner approval store: {0}")]
    Store(String),
    #[error("expected nonempty cluster and host IDs and a positive, representable TTL")]
    InvalidConfiguration,
    #[error("invalid uncompressed P-256 approval public key")]
    InvalidKey,
    #[error("unpaired owner approval key")]
    UntrustedSigner,
    #[error("owner approval key revoked")]
    RevokedKey,
    #[error("unknown approval")]
    UnknownApproval,
    #[error("approval already consumed or resolved")]
    AlreadyConsumed,
    #[error("approval challenge expired")]
    Expired,
    #[error("challenge nonce mismatch")]
    NonceMismatch,
    #[error("approval payload mismatch")]
    PayloadMismatch,
    #[error("invalid owner approval signature")]
    InvalidSignature,
    #[error("host clock unavailable")]
    Clock,
    #[error("secure nonce generation failed")]
    Entropy,
    #[error("could not encode the approval request")]
    Encoding,
    #[error("approval state lock poisoned")]
    Poisoned,
    #[error("engine event stream closed")]
    Closed,
    #[error("missed {0} engine events, outstanding challenges invalidated")]
    Lagged(u64),
}

struct Entry {
    session_id: String,
    expires_at: u64,
    deadline: Instant,
    // Keep a tombstone until expiry. Never retain the command after resolution.
    pending: Option<HitlApprovalChallenge>,
}

impl Entry {
    fn expired(&self, now: u64) -> bool {
        now >= self.expires_at || Instant::now() >= self.deadline
    }
}

#[derive(Default)]
struct State {
    // None permanently revokes the canonical public key, irrespective of transport identity.
    keys: HashMap<OwnerKeyId, Option<VerifyingKey>>,
    approvals: HashMap<String, Entry>,
}

pub struct HitlApprovalBridge {
    cluster_fp: String,
    host_node_id: String,
    ttl_secs: u64,
    state: Mutex<State>,
    store: Option<PathBuf>,
}

// Avoid printing pending commands when an enclosing service is logged.
impl std::fmt::Debug for HitlApprovalBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HitlApprovalBridge")
            .field("host_node_id", &self.host_node_id)
            .field("ttl_secs", &self.ttl_secs)
            .finish_non_exhaustive()
    }
}

fn unix_time() -> Result<u64, HitlError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| HitlError::Clock)
}

impl HitlApprovalBridge {
    pub fn new(cluster_fp: String, host_node_id: String, ttl_secs: u64) -> Result<Self, HitlError> {
        if cluster_fp.trim().is_empty()
            || host_node_id.trim().is_empty()
            || ttl_secs == 0
            || Instant::now()
                .checked_add(Duration::from_secs(ttl_secs))
                .is_none()
        {
            return Err(HitlError::InvalidConfiguration);
        }
        Ok(Self {
            cluster_fp,
            host_node_id,
            ttl_secs,
            state: Mutex::default(),
            store: None,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, HitlError> {
        self.state.lock().map_err(|_| HitlError::Poisoned)
    }

    /// Trusted local operation following owner confirmation of the key fingerprint.
    pub fn register_owner(
        &self,
        registration: &HitlPairingRegistration,
    ) -> Result<OwnerKeyId, HitlError> {
        let bytes = &registration.public_key_sec1;
        if bytes.len() != 65 || bytes[0] != 4 {
            return Err(HitlError::InvalidKey);
        }
        let key = VerifyingKey::from_sec1_bytes(bytes).map_err(|_| HitlError::InvalidKey)?;
        let id = Sha256::digest(bytes).into();
        let mut state = self.lock()?;
        match state.keys.get(&id) {
            Some(None) => return Err(HitlError::RevokedKey),
            Some(Some(_)) => return Ok(id),
            None => {}
        }
        state.keys.insert(id, Some(key));
        if let Err(error) = self.save(&state) {
            state.keys.remove(&id);
            return Err(error);
        }
        Ok(id)
    }

    pub fn revoke_owner(&self, id: OwnerKeyId) -> Result<(), HitlError> {
        // Even on I/O failure the live process must stop trusting this key.
        let mut state = self.lock()?;
        state.keys.insert(id, None);
        self.save(&state)
    }

    pub fn subscribe(&self, engine: &WorkbenchEngine) -> HitlSubscription<'_> {
        HitlSubscription {
            bridge: self,
            events: engine.subscribe_events(),
        }
    }

    fn issue(&self, approval: ApprovalSummary) -> Result<Option<HitlApprovalChallenge>, HitlError> {
        let raw_payload = serde_json::to_string(&ApprovalRequestWire {
            worker_id: approval.worker_id,
            session_id: Some(approval.session_id.clone()),
            cmd: approval.cmd,
            cwd: approval.cwd,
        })
        .map_err(|_| HitlError::Encoding)?;
        let raw_payload_sha256 = Sha256::digest(raw_payload.as_bytes()).into();
        let mut state = self.lock()?;
        let now = unix_time()?;
        state.approvals.retain(|_, entry| !entry.expired(now));
        // ApprovalRequested is repeated when a queued item reaches the front.
        if let Some(entry) = state.approvals.get(&approval.approval_id) {
            if entry
                .pending
                .as_ref()
                .is_some_and(|p| p.raw_payload_sha256 != raw_payload_sha256)
            {
                return Err(HitlError::PayloadMismatch);
            }
            return Ok(None);
        }
        let mut challenge_nonce = [0; 32];
        getrandom::fill(&mut challenge_nonce).map_err(|_| HitlError::Entropy)?;
        let expires_at = now
            .checked_add(self.ttl_secs)
            .ok_or(HitlError::InvalidConfiguration)?;
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(self.ttl_secs))
            .ok_or(HitlError::InvalidConfiguration)?;
        let challenge = HitlApprovalChallenge {
            cluster_fp: self.cluster_fp.clone(),
            host_node_id: self.host_node_id.clone(),
            approval_id: approval.approval_id,
            challenge_nonce,
            raw_payload,
            raw_payload_sha256,
            expires_at,
        };
        state.approvals.insert(
            challenge.approval_id.clone(),
            Entry {
                session_id: approval.session_id,
                expires_at,
                deadline,
                pending: Some(challenge.clone()),
            },
        );
        Ok(Some(challenge))
    }

    /// Issues a single engine resolution command. No caller-supplied session,
    /// command, expiry, cluster or host is accepted from the phone.
    pub fn verify_and_consume(
        &self,
        receipt: &HitlSignedReceipt,
    ) -> Result<ClientCommand, HitlError> {
        // Serialize verification, revocation, local dismissal and consumption.
        let mut state = self.lock()?;
        let State { keys, approvals } = &mut *state;
        let entry = approvals
            .get_mut(&receipt.approval_id)
            .ok_or(HitlError::UnknownApproval)?;
        let challenge = entry.pending.as_ref().ok_or(HitlError::AlreadyConsumed)?;
        if entry.expired(unix_time()?) {
            return Err(HitlError::Expired);
        }
        if challenge.challenge_nonce != receipt.challenge_nonce {
            return Err(HitlError::NonceMismatch);
        }
        if challenge.raw_payload_sha256 != receipt.raw_payload_sha256 {
            return Err(HitlError::PayloadMismatch);
        }
        let key = keys
            .get(&receipt.signer_key_id)
            .ok_or(HitlError::UntrustedSigner)?
            .as_ref()
            .ok_or(HitlError::RevokedKey)?;
        let signature =
            Signature::from_der(&receipt.signature_der).map_err(|_| HitlError::InvalidSignature)?;
        key.verify(&challenge.signing_transcript(receipt.decision), &signature)
            .map_err(|_| HitlError::InvalidSignature)?;
        if entry.expired(unix_time()?) {
            return Err(HitlError::Expired);
        }
        entry.pending = None;
        Ok(ClientCommand::ResolveApproval {
            session_id: entry.session_id.clone(),
            approval_id: receipt.approval_id.clone(),
            decision: match receipt.decision {
                HitlDecision::AllowOnce => ApprovalDecision::AllowOnce,
                HitlDecision::Deny => ApprovalDecision::Deny { reason: None },
            },
        })
    }
}

#[derive(Debug)]
pub struct HitlSubscription<'a> {
    bridge: &'a HitlApprovalBridge,
    events: broadcast::Receiver<(u64, ServerEvent)>,
}

impl HitlSubscription<'_> {
    /// Skip unrelated events. A lagged receiver may have missed local resolutions,
    /// so outstanding receipts fail closed and the caller can report the gap.
    pub async fn recv(&mut self) -> Result<HitlApprovalChallenge, HitlError> {
        loop {
            match self.events.recv().await {
                Ok((
                    _,
                    ServerEvent::ApprovalRequested {
                        session_id,
                        approval,
                        ..
                    },
                )) => {
                    if session_id != approval.session_id {
                        return Err(HitlError::PayloadMismatch);
                    }
                    if let Some(challenge) = self.bridge.issue(approval)? {
                        return Ok(challenge);
                    }
                }
                Ok((_, ServerEvent::ApprovalResolved { approval_id, .. })) => {
                    if let Some(entry) = self.bridge.lock()?.approvals.get_mut(&approval_id) {
                        entry.pending = None;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    self.bridge.lock()?.approvals.clear();
                    return Err(match err {
                        broadcast::error::RecvError::Closed => HitlError::Closed,
                        broadcast::error::RecvError::Lagged(n) => HitlError::Lagged(n),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{SigningKey, signature::Signer};

    fn bridge() -> HitlApprovalBridge {
        HitlApprovalBridge::new("cluster".into(), "host".into(), 60).expect("valid config")
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_slice(&[seed; 32]).expect("fixture signing key")
    }

    fn registration(key: &SigningKey) -> HitlPairingRegistration {
        HitlPairingRegistration {
            public_key_sec1: key
                .verifying_key()
                .to_encoded_point(false)
                .as_bytes()
                .to_vec(),
        }
    }

    fn request() -> ApprovalSummary {
        ApprovalSummary {
            session_id: "session".into(),
            approval_id: "apr-1".into(),
            worker_id: "agent".into(),
            cwd: "/work/测试".into(),
            cmd: format!("  echo '雪'\n{}\nlast line  ", "x".repeat(8192)),
            always_allow_bin: Some("echo".into()),
        }
    }

    fn sign(
        key: &SigningKey,
        challenge: &HitlApprovalChallenge,
        decision: HitlDecision,
    ) -> HitlSignedReceipt {
        let signature: Signature = key.sign(&challenge.signing_transcript(decision));
        HitlSignedReceipt {
            approval_id: challenge.approval_id.clone(),
            challenge_nonce: challenge.challenge_nonce,
            raw_payload_sha256: challenge.raw_payload_sha256,
            decision,
            signer_key_id: Sha256::digest(registration(key).public_key_sec1).into(),
            signature_der: signature.to_der().as_bytes().to_vec(),
        }
    }

    fn setup() -> (HitlApprovalBridge, HitlApprovalChallenge, SigningKey) {
        let bridge = bridge();
        let owner = key(1);
        bridge.register_owner(&registration(&owner)).expect("pair");
        let challenge = bridge.issue(request()).expect("issue").expect("new");
        (bridge, challenge, owner)
    }

    #[test]
    fn binds_complete_untrimmed_request_and_only_resolves_once() {
        for decision in [HitlDecision::AllowOnce, HitlDecision::Deny] {
            let (bridge, challenge, owner) = setup();
            let raw: ApprovalRequestWire =
                serde_json::from_str(&challenge.raw_payload).expect("raw action");
            let summary = request();
            assert_eq!(raw.cmd, summary.cmd);
            assert_eq!(raw.cwd, summary.cwd);
            assert_eq!(raw.worker_id, summary.worker_id);
            assert_eq!(raw.session_id.as_ref(), Some(&summary.session_id));
            assert_eq!(
                challenge.raw_payload_sha256[..],
                Sha256::digest(&challenge.raw_payload)[..]
            );
            assert!(bridge.issue(request()).expect("duplicate").is_none());
            let receipt = sign(&owner, &challenge, decision);
            let ClientCommand::ResolveApproval {
                session_id,
                approval_id,
                decision: action,
            } = bridge
                .verify_and_consume(&receipt)
                .expect("valid signature")
            else {
                panic!("expected resolution")
            };
            assert_eq!(session_id, summary.session_id);
            assert_eq!(approval_id, summary.approval_id);
            assert_eq!(
                action,
                match decision {
                    HitlDecision::AllowOnce => ApprovalDecision::AllowOnce,
                    HitlDecision::Deny => ApprovalDecision::Deny { reason: None },
                }
            );
            assert!(bridge.issue(request()).expect("duplicate").is_none());
            assert_eq!(
                bridge.verify_and_consume(&receipt).expect_err("replay"),
                HitlError::AlreadyConsumed
            );
        }
    }

    #[test]
    fn concurrent_opposite_decisions_produce_one_command() {
        let (bridge, challenge, owner) = setup();
        let allow = sign(&owner, &challenge, HitlDecision::AllowOnce);
        let deny = sign(&owner, &challenge, HitlDecision::Deny);
        let barrier = std::sync::Barrier::new(2);
        let consume = |r: &HitlSignedReceipt| {
            barrier.wait();
            bridge.verify_and_consume(r)
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| consume(&allow));
            let b = consume(&deny);
            assert!(matches!(
                (a.join().expect("join"), b),
                (Ok(_), Err(HitlError::AlreadyConsumed)) | (Err(HitlError::AlreadyConsumed), Ok(_))
            ));
        });
    }

    #[test]
    fn tampering_cannot_consume_or_rebind_a_prompt() {
        let (bridge, challenge, owner) = setup();
        let valid = sign(&owner, &challenge, HitlDecision::Deny);
        let reject = |r: &HitlSignedReceipt, expected| {
            assert_eq!(bridge.verify_and_consume(r).expect_err("reject"), expected)
        };
        let mut altered = valid.clone();
        altered.decision = HitlDecision::AllowOnce;
        reject(&altered, HitlError::InvalidSignature);
        altered = valid.clone();
        altered.signature_der.truncate(4);
        reject(&altered, HitlError::InvalidSignature);
        altered = valid.clone();
        altered.approval_id.push('2');
        reject(&altered, HitlError::UnknownApproval);
        altered = valid.clone();
        altered.challenge_nonce[31] ^= 1;
        reject(&altered, HitlError::NonceMismatch);
        let mut changed = challenge.clone();
        changed.raw_payload.push(' ');
        changed.raw_payload_sha256 = Sha256::digest(&changed.raw_payload).into();
        reject(
            &sign(&owner, &changed, valid.decision),
            HitlError::PayloadMismatch,
        );
        for field in ["cluster", "host", "approval", "deadline"] {
            let mut changed = challenge.clone();
            match field {
                "cluster" => changed.cluster_fp.push('!'),
                "host" => changed.host_node_id.push('!'),
                "approval" => changed.approval_id.push('!'),
                _ => changed.expires_at += 1,
            }
            let mut forged = sign(&owner, &changed, valid.decision);
            forged.approval_id.clone_from(&valid.approval_id);
            reject(&forged, HitlError::InvalidSignature);
        }
        bridge.verify_and_consume(&valid).expect("still pending");
    }

    #[test]
    fn store_is_scope_bound_and_revocations_survive_restart() {
        let path = std::env::temp_dir().join(format!("hitl-{}.json", uuid::Uuid::new_v4()));
        let open = || HitlApprovalBridge::open("cluster".into(), "host".into(), 60, path.clone());
        let owner = key(1);
        let bridge = open().unwrap();
        let old = bridge.issue(request()).unwrap().unwrap();
        let stale = sign(&owner, &old, HitlDecision::AllowOnce);
        assert_eq!(
            bridge.verify_and_consume(&stale).unwrap_err(),
            HitlError::UntrustedSigner
        );
        let id = bridge.register_owner(&registration(&owner)).unwrap();
        bridge.verify_and_consume(&stale).unwrap();
        drop(bridge);
        let fresh = open().unwrap();
        let current = fresh.issue(request()).unwrap().unwrap();
        assert_eq!(
            fresh.verify_and_consume(&stale).unwrap_err(),
            HitlError::NonceMismatch
        );
        fresh
            .verify_and_consume(&sign(&owner, &current, HitlDecision::Deny))
            .unwrap();
        fresh.revoke_owner(id).unwrap();
        drop(fresh);
        assert_eq!(
            open().unwrap().register_owner(&registration(&owner)),
            Err(HitlError::RevokedKey)
        );
        assert!(HitlApprovalBridge::open("other".into(), "host".into(), 60, path.clone()).is_err());
        std::fs::write(&path, "{").unwrap();
        assert!(matches!(open(), Err(HitlError::Store(_))));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn restart_reusing_approval_and_key_rejects_old_nonce() {
        let (_, old, owner) = setup();
        let (fresh, current, _) = setup();
        assert_ne!(old.challenge_nonce, current.challenge_nonce);
        let stale = sign(&owner, &old, HitlDecision::AllowOnce);
        assert_eq!(
            fresh.verify_and_consume(&stale).expect_err("stale"),
            HitlError::NonceMismatch
        );
    }

    #[test]
    fn expiry_is_exclusive_and_clock_rollback_cannot_extend_it() {
        assert!(HitlApprovalBridge::new("c".into(), "h".into(), 0).is_err());
        for wall_clock in [true, false] {
            let (bridge, challenge, owner) = setup();
            let receipt = sign(&owner, &challenge, HitlDecision::AllowOnce);
            {
                let mut state = bridge.lock().expect("state");
                let entry = state
                    .approvals
                    .get_mut(&challenge.approval_id)
                    .expect("pending");
                if wall_clock {
                    entry.expires_at = unix_time().expect("clock");
                } else {
                    entry.deadline = Instant::now();
                }
            }
            assert_eq!(
                bridge.verify_and_consume(&receipt).expect_err("expired"),
                HitlError::Expired
            );
        }
    }

    #[test]
    fn untrusted_forged_and_revoked_keys_do_not_consume() {
        let (bridge, challenge, owner) = setup();
        let other = key(2);
        let receipt = sign(&owner, &challenge, HitlDecision::AllowOnce);
        let second = sign(&other, &challenge, HitlDecision::Deny);
        assert_eq!(
            bridge.verify_and_consume(&second).expect_err("unknown"),
            HitlError::UntrustedSigner
        );
        let mut forged = second.clone();
        forged.signer_key_id = receipt.signer_key_id;
        assert_eq!(
            bridge.verify_and_consume(&forged).expect_err("forgery"),
            HitlError::InvalidSignature
        );
        bridge.revoke_owner(receipt.signer_key_id).expect("revoke");
        assert_eq!(
            bridge.verify_and_consume(&receipt).expect_err("revoked"),
            HitlError::RevokedKey
        );
        assert_eq!(
            bridge.register_owner(&registration(&owner)),
            Err(HitlError::RevokedKey)
        );
        for bytes in [
            vec![4; 65],
            owner
                .verifying_key()
                .to_encoded_point(true)
                .as_bytes()
                .to_vec(),
        ] {
            assert_eq!(
                bridge.register_owner(&HitlPairingRegistration {
                    public_key_sec1: bytes
                }),
                Err(HitlError::InvalidKey)
            );
        }
        bridge
            .register_owner(&registration(&other))
            .expect("other owner");
        bridge.verify_and_consume(&second).expect("independent key");
    }

    #[tokio::test]
    async fn engine_events_dismiss_locally_resolved_prompts_and_fail_closed_on_lag() {
        let bridge = bridge();
        let (tx, events) = broadcast::channel(4);
        let mut subscription = HitlSubscription {
            bridge: &bridge,
            events,
        };
        let requested = ServerEvent::ApprovalRequested {
            session_id: "session".into(),
            approval: request(),
            pending_count: 1,
        };
        tx.send((1, ServerEvent::SessionsChanged))
            .expect("unrelated");
        tx.send((2, requested.clone())).expect("request");
        let challenge = subscription.recv().await.expect("challenge");
        tx.send((
            3,
            ServerEvent::ApprovalResolved {
                session_id: "session".into(),
                approval_id: "apr-1".into(),
                remaining_count: 0,
            },
        ))
        .expect("resolve");
        tx.send((4, requested)).expect("duplicate");
        let mut next = request();
        next.approval_id = "apr-2".into();
        tx.send((
            5,
            ServerEvent::ApprovalRequested {
                session_id: "session".into(),
                approval: next,
                pending_count: 1,
            },
        ))
        .expect("another");
        let next = subscription.recv().await.expect("next");
        assert_eq!(next.approval_id, "apr-2");
        let receipt = sign(&key(1), &challenge, HitlDecision::Deny);
        assert_eq!(
            bridge.verify_and_consume(&receipt).expect_err("resolved"),
            HitlError::AlreadyConsumed
        );
        for n in 6..11 {
            tx.send((n, ServerEvent::SessionsChanged)).expect("event");
        }
        assert_eq!(subscription.recv().await, Err(HitlError::Lagged(1)));
        assert!(bridge.lock().expect("state").approvals.is_empty());
    }
}
