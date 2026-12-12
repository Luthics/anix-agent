//! Node-pinned approval RPC. Never put receipts in the unauthenticated
//! Maildir reply queue or fall back to a different transport or peer.
use super::*;
use hive_router::MaildirHeaders;
use hive_wire::hitl::{HitlApprovalChallenge, HitlSignedChallenge, HitlSignedReceipt};

const PREFIX: &str = "hitl-";

#[derive(Debug)]
struct Request {
    device: String,
    tx: oneshot::Sender<(VerifiedCaller, MaildirEnvelope)>,
}

#[derive(Debug, Default)]
pub(super) struct Pending(Mutex<HashMap<String, Request>>);

struct Cleanup<'a> {
    pending: &'a Pending,
    id: String,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Ok(mut requests) = self.pending.0.lock() {
            requests.remove(&self.id);
        }
    }
}

impl Pending {
    pub(super) fn dispatch(&self, caller: &VerifiedCaller, envelope: &MaildirEnvelope) -> bool {
        let Some(id) = envelope
            .headers
            .in_reply_to
            .as_deref()
            .filter(|s| s.starts_with(PREFIX))
        else {
            return false;
        };
        if let Ok(mut requests) = self.0.lock()
            && requests
                .get(id)
                .is_some_and(|req| req.device == caller.display_id())
            && let Some(req) = requests.remove(id)
        {
            let _ = req.tx.send((caller.clone(), envelope.clone()));
        }
        true
    }
}

impl RelayClientHandle {
    /// Only an authenticated, ACL-authorized device can receive the raw command.
    /// The host bridge must additionally verify the independent owner signature.
    pub async fn request_hitl(
        &self,
        cert: &NodeCert,
        challenge: HitlApprovalChallenge,
    ) -> Result<(VerifiedCaller, HitlSignedReceipt), String> {
        let device = cert.payload.node_id.as_str();
        let pq = self.pq_config.as_ref().ok_or("missing relay identity")?;
        let mesh = self.ctx.mesh_shared.as_ref().ok_or("missing mesh ACL")?;
        if challenge.host_node_id != self.node_id
            || challenge.cluster_fp != pq.verifier.cluster_fp()
            || device.is_empty()
            || !device
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return Err("invalid HITL target or scope".into());
        }
        let authorize = |caller: &VerifiedCaller| {
            if mesh.caller_revoked(caller)
                || !mesh
                    .acl_engine()
                    .check_for_target(
                        caller,
                        mesh.local_node_target().as_ref(),
                        &Action::HitlResolve,
                    )
                    .allowed
            {
                return Err("device cannot resolve approvals".to_owned());
            }
            Ok(())
        };
        let peer = pq
            .verifier
            .verify_cert(cert, hive_auth::now_unix_secs())
            .map_err(|e| e.to_string())?;
        authorize(&peer.caller)?;
        let id = format!("{PREFIX}{}", Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        let _cleanup = Cleanup {
            pending: &self.pending_hitl,
            id: id.clone(),
        };
        self.pending_hitl.0.lock().map_err(|_| "HITL lock")?.insert(
            id.clone(),
            Request {
                device: device.into(),
                tx,
            },
        );
        let timeout = Duration::from_secs(
            challenge
                .expires_at
                .saturating_sub(hive_auth::now_unix_secs()),
        );
        if timeout.is_zero() {
            return Err("expired challenge".into());
        }
        let approval_id = challenge.approval_id.clone();
        let signature_b64 = pq.identity.signing.sign_domain_b64(
            HitlSignedChallenge::DOMAIN,
            &challenge.host_transcript(device),
        );
        let request = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(id),
                from: Some(self.node_id.clone()),
                reply_to: Some(format!("anixr-reply://{}", self.node_id)),
                extra: BTreeMap::from([("to".into(), format!("cap://hitl.{device}"))]),
                ..Default::default()
            },
            body: serde_json::to_string(&HitlSignedChallenge {
                challenge,
                signature_b64,
            })
            .map_err(|e| e.to_string())?,
        };
        self.deliver_checked(device, request, Some(cert))?;
        let (caller, reply) = tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| "HITL timeout")?
            .map_err(|_| "HITL canceled")?;
        if caller != peer.caller || reply.headers.exit_code.unwrap_or_default() != 0 {
            return Err("invalid HITL reply".into());
        }
        authorize(&caller)?;
        let receipt: HitlSignedReceipt =
            serde_json::from_str(&reply.body).map_err(|_| "invalid HITL receipt")?;
        if receipt.approval_id != approval_id {
            return Err("mismatched HITL approval".into());
        }
        Ok((caller, receipt))
    }
}
