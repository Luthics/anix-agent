//! Opt-in, non-streaming inference egress. The host supplies an adapter to
//! its external provider. No API credentials or provider HTTP clients live here.
//! First turn: cap://llm.egress. Send increments to peer://<owner_node> with
//! owner_node retained. On failover, keep that hint when retrying via anycast.
use hive_auth::{Action, VerifiedCaller};
use hive_wire::egress::{EgressChatRequest, EgressChatResponse, EgressInput};
use serde_json::Value;
use std::{collections::VecDeque, sync::Arc};
use thiserror::Error;

use crate::{LogicalTarget, MeshSharedState};

pub const CAPABILITY: &str = "llm.egress";
const MAX_SESSIONS: usize = 128;
const MAX_PER_CALLER: usize = 16;
const MAX_CONTEXT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EgressError {
    #[error("egress access denied")]
    Denied,
    #[error("invalid egress request")]
    InvalidRequest,
    #[error("streaming requires a tunnel")]
    Streaming,
    #[error("session history unavailable")]
    MissingSession,
    #[error("context limit exceeded")]
    ContextLimit,
    #[error("upstream provider failed")]
    Upstream,
}

/// Authority for history lookup comes from the authenticated transport.
/// Never key provider state by the device-supplied session ID alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressSession {
    pub node_id: String,
    pub key_fp: Option<String>,
    pub session_id: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct EgressTurn {
    pub input: EgressInput,
    pub output: Value,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct EgressContext {
    pub model: Option<String>,
    pub turns: Vec<EgressTurn>,
}

pub trait EgressProvider: Send + 'static {
    /// Restore trusted prior turns for this identity on an owner/cache miss.
    /// Never silently start over midway through a tool call.
    fn rebuild(&mut self, _session: &EgressSession) -> Result<EgressContext, EgressError> {
        Err(EgressError::MissingSession)
    }

    fn complete(
        &mut self,
        session: &EgressSession,
        context: &EgressContext,
        input: &EgressInput,
    ) -> Result<Value, EgressError>;
}

pub struct LlmEgressService {
    mesh: Arc<MeshSharedState>,
    provider: Box<dyn EgressProvider>,
    // Least recently used first. Serialize turns on the gateway's bounded worker.
    sessions: VecDeque<(EgressSession, EgressContext)>,
}

impl std::fmt::Debug for LlmEgressService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmEgressService")
            .field("owner_node", &self.mesh.node_id)
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

impl LlmEgressService {
    pub fn new(mesh: Arc<MeshSharedState>, provider: impl EgressProvider) -> Self {
        Self {
            mesh,
            provider: Box::new(provider),
            sessions: VecDeque::new(),
        }
    }

    pub(crate) fn handle_json(&mut self, caller: &VerifiedCaller, body: &str) -> (i32, String) {
        let result = serde_json::from_str(body)
            .map_err(|_| EgressError::InvalidRequest)
            .and_then(|request| self.chat(caller, request))
            .and_then(|response| {
                serde_json::to_string(&response).map_err(|_| EgressError::Upstream)
            });
        match result {
            Ok(body) => (0, body),
            Err(err) => {
                let code = match err {
                    EgressError::Denied => 77,
                    EgressError::Upstream => 69,
                    _ => 65,
                };
                (code, err.to_string())
            }
        }
    }

    fn authorize(&self, caller: &VerifiedCaller) -> Result<(), EgressError> {
        if self.mesh.caller_revoked(caller)
            || !self
                .mesh
                .acl_engine()
                .check_for_target(
                    caller,
                    self.mesh.local_node_target().as_ref(),
                    &Action::Capability(CAPABILITY.into()),
                )
                .allowed
        {
            return Err(EgressError::Denied);
        }
        Ok(())
    }

    /// Accept only transport-verified callers. Re-check the current CRL and ACL
    /// at execution time, including after a wait in the gateway queue.
    pub fn chat(
        &mut self,
        caller: &VerifiedCaller,
        request: EgressChatRequest,
    ) -> Result<EgressChatResponse, EgressError> {
        self.authorize(caller)?;
        if request.stream {
            return Err(EgressError::Streaming);
        }
        if request.session_id.trim().is_empty()
            || request.session_id.len() > 256
            || request
                .owner_node
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
        {
            return Err(EgressError::InvalidRequest);
        }
        let key = EgressSession {
            node_id: caller.display_id().into(),
            key_fp: match caller {
                VerifiedCaller::LocalAdmin => None,
                VerifiedCaller::RemoteNode { key_fp, .. } => Some(key_fp.clone()),
            },
            session_id: request.session_id.clone(),
        };
        let index = self.sessions.iter().position(|(id, _)| id == &key);
        let mut context = match index {
            Some(i) => self.sessions[i].1.clone(),
            None if request.owner_node.is_some()
                || matches!(request.input, EgressInput::ToolOutput { .. }) =>
            {
                self.provider.rebuild(&key)?
            }
            None => EgressContext::default(),
        };
        if request.model.is_some() {
            context.model = request.model;
        }
        check_size(&(&context, &request.input))?;
        self.authorize(caller)?;
        let output = self.provider.complete(&key, &context, &request.input)?;
        self.authorize(caller)?;
        context.turns.push(EgressTurn {
            input: request.input,
            output: output.clone(),
        });
        check_size(&context)?;

        // Commit only successful turns. A failed call cannot poison later history.
        if let Some(i) = index {
            self.sessions.remove(i);
        } else {
            let mut own = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, (id, _))| id.key_fp == key.key_fp);
            if let Some((oldest, _)) = own.next()
                && own.count() + 1 >= MAX_PER_CALLER
            {
                self.sessions.remove(oldest);
            } else if self.sessions.len() >= MAX_SESSIONS {
                self.sessions.pop_front();
            }
        }
        self.sessions.push_back((key, context));
        Ok(EgressChatResponse {
            session_id: request.session_id,
            owner_node: self.mesh.node_id.clone(),
            output,
        })
    }
}

fn check_size(value: &impl serde::Serialize) -> Result<(), EgressError> {
    if serde_json::to_vec(value)
        .map_err(|_| EgressError::InvalidRequest)?
        .len()
        > MAX_CONTEXT_BYTES
    {
        return Err(EgressError::ContextLimit);
    }
    Ok(())
}

/// Apply the identical capability ACL to direct sticky turns and anycast.
pub(crate) fn is_target(target: &LogicalTarget, local: &str, body: &str) -> bool {
    match target {
        LogicalTarget::Capability(cap) => cap == CAPABILITY,
        LogicalTarget::Peer(peer) if peer == local => {
            serde_json::from_str::<EgressChatRequest>(body)
                .is_ok_and(|req| req.owner_node.as_deref() == Some(local))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WakeSignal;
    use std::sync::mpsc;

    struct Echo;
    impl EgressProvider for Echo {
        fn complete(
            &mut self,
            _: &EgressSession,
            context: &EgressContext,
            _: &EgressInput,
        ) -> Result<Value, EgressError> {
            Ok(context.turns.len().into())
        }
    }

    fn service() -> LlmEgressService {
        let mesh = MeshSharedState::new(
            "owner".into(),
            "local://owner".into(),
            None,
            Default::default(),
            Default::default(),
            String::new(),
            mpsc::channel().0,
            mpsc::channel().0,
            Arc::new(WakeSignal::new()),
        );
        LlmEgressService::new(mesh, Echo)
    }

    fn turn(id: usize) -> EgressChatRequest {
        EgressChatRequest {
            session_id: id.to_string(),
            input: EgressInput::User {
                text: "next".into(),
            },
            stream: false,
            model: None,
            owner_node: None,
        }
    }

    #[test]
    fn eviction_preserves_recent_sessions_and_requires_recovery_even_on_same_owner() {
        let mut service = service();
        let caller = VerifiedCaller::LocalAdmin;
        for i in 0..MAX_PER_CALLER {
            service.chat(&caller, turn(i)).unwrap();
        }
        let sticky = |id| EgressChatRequest {
            owner_node: Some("owner".into()),
            ..turn(id)
        };
        assert_eq!(service.chat(&caller, sticky(0)).unwrap().output, 1);
        service.chat(&caller, turn(MAX_PER_CALLER)).unwrap();
        assert_eq!(
            service.chat(&caller, sticky(1)),
            Err(EgressError::MissingSession)
        );
        assert_eq!(service.chat(&caller, sticky(0)).unwrap().output, 2);
        assert_eq!(service.sessions.len(), MAX_PER_CALLER);
    }

    #[test]
    fn malformed_and_oversized_inputs_leave_no_history() {
        let mut service = service();
        let caller = VerifiedCaller::LocalAdmin;
        assert_eq!(service.handle_json(&caller, "{}").0, 65);
        let mut request = turn(0);
        request.session_id.clear();
        assert_eq!(
            service.chat(&caller, request),
            Err(EgressError::InvalidRequest)
        );
        let mut request = turn(0);
        request.input = EgressInput::User {
            text: "x".repeat(MAX_CONTEXT_BYTES),
        };
        assert_eq!(
            service.chat(&caller, request),
            Err(EgressError::ContextLimit)
        );
        assert!(service.sessions.is_empty());
    }
}
