use super::*;
use anix_hive::MeshSharedState;
use tokio::task::{JoinHandle, JoinSet};

impl HitlApprovalBridge {
    /// Subscribe synchronously before returning. Abort the handle to stop delivery.
    /// Local UI approval remains available throughout transport failures.
    pub fn start_delivery(
        self: Arc<Self>,
        engine: WorkbenchEngine,
        mesh: Arc<MeshSharedState>,
        device: String,
    ) -> JoinHandle<()> {
        let events = engine.subscribe_events();
        tokio::spawn(async move {
            let mut subscription = HitlSubscription {
                bridge: &self,
                events,
            };
            let mut requests = JoinSet::new();
            loop {
                tokio::select! {
                    next = subscription.recv() => {
                        let challenge = match next {
                            Ok(challenge) => challenge,
                            Err(HitlError::Closed) => break,
                            Err(err) => {
                                eprintln!("HITL subscription: {err}");
                                continue;
                            }
                        };
                        let Ok(target) = self.paired_device(&device) else {continue};
                        let Some(relay) = mesh.relay_client() else {continue};
                        requests.spawn(async move {relay.request_hitl(&target, challenge).await});
                    }
                    Some(result) = requests.join_next(), if !requests.is_empty() => {
                        match result {
                            // Never consume an in-flight response under stale trust after re-enrollment.
                            Ok(Ok(_)) if mesh.pq_config().is_none_or(|pq| !Arc::ptr_eq(&self.verifier, &pq.verifier)) => continue,
                            Ok(Ok((caller, receipt))) => match self.verify_and_consume(&caller, &receipt) {
                                Ok(command) => {
                                    if engine.resolve_hitl_signed_command(command).is_err() {
                                        eprintln!("HITL could not resolve approval");
                                    }
                                }
                                Err(err) => eprintln!("HITL receipt rejected: {err}"),
                            },
                            Ok(Err(err)) => eprintln!("HITL delivery failed: {err}"),
                            Err(_) => eprintln!("HITL delivery task failed"),
                        }
                    }
                }
            }
        })
    }
}
