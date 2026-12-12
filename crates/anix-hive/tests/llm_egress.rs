use anix_hive::{
    DaemonConfig, EgressProvider, HiveGateway, LlmEgressService, MaildirEnvelope, MaildirHeaders,
    RelayFrame,
    egress::{EgressContext, EgressError, EgressSession, EgressTurn},
    mesh_http,
};
use futures_util::{SinkExt, StreamExt};
use hive_auth::{
    AclRule, Action, AdminAuthority, IdentityStore, NodeCert, NodeIdentity, NodeRole,
    RelaySessionCache, VerifiedCaller, now_unix_secs,
};
use hive_wire::egress::{EgressChatRequest, EgressChatResponse, EgressInput};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Default)]
struct Offline(Arc<AtomicUsize>);

impl EgressProvider for Offline {
    fn rebuild(&mut self, session: &EgressSession) -> Result<EgressContext, EgressError> {
        if session.session_id != "recover" {
            return Err(EgressError::MissingSession);
        }
        Ok(EgressContext {
            model: Some("old".into()),
            turns: vec![EgressTurn {
                input: user("question"),
                output: json!({"call":"1"}),
            }],
        })
    }

    fn complete(
        &mut self,
        session: &EgressSession,
        context: &EgressContext,
        input: &EgressInput,
    ) -> Result<Value, EgressError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if input == &user("fail") {
            return Err(EgressError::Upstream);
        }
        Ok(
            json!({"caller":session.node_id, "model":context.model, "count":context.turns.len(),
            "first":context.turns.first(), "input":input}),
        )
    }
}

fn user(text: &str) -> EgressInput {
    EgressInput::User { text: text.into() }
}
fn request(input: EgressInput) -> EgressChatRequest {
    EgressChatRequest {
        session_id: "same".into(),
        input,
        stream: false,
        model: None,
        owner_node: None,
    }
}
fn tool() -> EgressInput {
    EgressInput::ToolOutput {
        call_id: "1".into(),
        output: json!(42),
    }
}

struct Fixture {
    gateway: HiveGateway,
    admin: AdminAuthority,
    root: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(relay) = self.gateway.mesh_shared().unwrap().relay_client() {
            relay.shutdown();
        }
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}
impl Fixture {
    fn new(relay_url: Option<String>) -> Self {
        let root = std::env::temp_dir().join(format!("egress-{}", uuid::Uuid::new_v4()));
        let store = IdentityStore::new(root.join("identity"));
        let (admin, _, _) = store.bootstrap_or_load_admin("edge", None).unwrap();
        let gateway = HiveGateway::open(DaemonConfig {
            node_id: "edge".into(),
            inbox_dir: root.join("inbox"),
            identity_dir: Some(store.dir().to_owned()),
            acl_rules: vec![allow()],
            relay_url,
            ..Default::default()
        })
        .unwrap();
        Self {
            gateway,
            admin,
            root,
        }
    }
    fn issue(&mut self, name: &str, role: NodeRole) -> (NodeIdentity, NodeCert, VerifiedCaller) {
        let id = NodeIdentity::generate();
        let tags = if role == NodeRole::Worker {
            vec!["inference".into()]
        } else {
            vec![]
        };
        let cert = self
            .admin
            .issue_node_cert(
                name,
                role,
                tags,
                id.signing.public_key(),
                id.kem.public_key(),
                3600,
            )
            .unwrap()
            .0;
        let pq = self.gateway.mesh_shared().unwrap().pq_config().unwrap();
        let caller = pq
            .verifier
            .verify_cert(&cert, now_unix_secs())
            .unwrap()
            .caller;
        (id, cert, caller)
    }
}

fn allow() -> AclRule {
    AclRule {
        src: vec!["tag:inference".into()],
        dst: vec!["node:edge".into()],
        allow: vec!["cap:llm.egress".into()],
        deny: vec![],
    }
}

#[test]
fn acl_and_live_revocation_precede_provider_access() {
    let mut f = Fixture::new(None);
    let mesh = f.gateway.mesh_shared().unwrap();
    let provider = Offline::default();
    let mut service = LlmEgressService::new(mesh.clone(), provider.clone());
    let (_, _, readonly) = f.issue("reader", NodeRole::Readonly);
    let (_, cert, worker) = f.issue("board", NodeRole::Worker);
    let req = request(user("private"));
    assert_eq!(
        service.chat(&readonly, req.clone()),
        Err(EgressError::Denied)
    );
    mesh.set_acl_rules(vec![
        allow(),
        AclRule {
            deny: vec!["cap:llm.*".into()],
            ..allow()
        },
    ]);
    assert_eq!(service.chat(&worker, req.clone()), Err(EgressError::Denied));
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    mesh.set_acl_rules(vec![allow()]);
    service.chat(&worker, req.clone()).unwrap();
    let pq = mesh.pq_config().unwrap();
    pq.verifier
        .update_crl(f.admin.revoke_node("board").unwrap().crl)
        .unwrap();
    assert!(pq.verifier.verify_cert(&cert, now_unix_secs()).is_err());
    assert_eq!(service.chat(&worker, req), Err(EgressError::Denied));
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
}

#[test]
fn incremental_history_is_private_and_failed_turns_do_not_commit() {
    let mut f = Fixture::new(None);
    let (_, _, a) = f.issue("a", NodeRole::Worker);
    let (_, _, b) = f.issue("b", NodeRole::Worker);
    let mut service = LlmEgressService::new(f.gateway.mesh_shared().unwrap(), Offline::default());
    let mut first = request(user("private"));
    first.model = Some("small".into());
    let reply = service.chat(&a, first).unwrap();
    assert_eq!(reply.owner_node, "edge");
    assert_eq!(reply.session_id, "same");
    assert_eq!(
        service.chat(&b, request(user("new"))).unwrap().output["count"],
        0
    );
    assert_eq!(
        service.chat(&a, request(user("fail"))),
        Err(EgressError::Upstream)
    );
    let mut next = request(tool());
    next.owner_node = Some(reply.owner_node);
    let result = service.chat(&a, next).unwrap();
    assert_eq!(result.output["model"], "small");
    assert_eq!(result.output["count"], 1);
    assert_eq!(result.output["first"]["input"]["text"], "private");
    assert_eq!(result.output["first"]["output"], reply.output);
    assert_eq!(result.output["input"]["output"], 42);
}

#[test]
fn cache_miss_rebuilds_before_increment_or_fails_closed() {
    let f = Fixture::new(None);
    let provider = Offline::default();
    let mut service = LlmEgressService::new(f.gateway.mesh_shared().unwrap(), provider.clone());
    let caller = VerifiedCaller::LocalAdmin;
    let mut req = request(tool());
    req.owner_node = Some("offline-owner".into());
    assert_eq!(
        service.chat(&caller, req.clone()),
        Err(EgressError::MissingSession)
    );
    req.stream = true;
    assert_eq!(
        service.chat(&caller, req.clone()),
        Err(EgressError::Streaming)
    );
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    req.stream = false;
    req.session_id = "recover".into();
    let result = service.chat(&caller, req).unwrap();
    assert_eq!(result.owner_node, "edge");
    assert_eq!(result.output["model"], "old");
    assert_eq!(result.output["first"]["output"]["call"], "1");
    let next = service
        .chat(
            &caller,
            EgressChatRequest {
                owner_node: Some("edge".into()),
                session_id: "recover".into(),
                ..request(user("continue"))
            },
        )
        .unwrap();
    assert_eq!(next.output["count"], 2);
}

#[tokio::test]
async fn sealed_anycast_and_sticky_requests_share_acl_and_history() {
    tokio::time::timeout(Duration::from_secs(20), sealed_turns())
        .await
        .unwrap();
}

async fn sealed_turns() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut f = Fixture::new(Some(format!("http://{}", listener.local_addr().unwrap())));
    let (board, cert, _) = f.issue("board", NodeRole::Worker);
    let mesh = f.gateway.mesh_shared().unwrap();
    let pq = mesh.pq_config().unwrap();
    let provider = Offline::default();
    f.gateway.attach_llm_egress(provider.clone()).unwrap();
    assert!(
        mesh.topology_snapshot()
            .capabilities
            .contains(&"llm.egress".into())
    );
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    ws.send(Message::text(
        json!({"type":"directory","peers":[{"node_id":"board","cert":cert}]}).to_string(),
    ))
    .await
    .unwrap();
    let cache = RelaySessionCache::new();
    for (i, target) in ["cap://llm.egress", "peer://edge", "peer://edge"]
        .into_iter()
        .enumerate()
    {
        if i == 2 {
            mesh.set_acl_rules(vec![]);
        }
        let mut turn = request(user("increment"));
        if i > 0 {
            turn.owner_node = Some("edge".into());
        }
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some(format!("id-{i}")),
                from: Some("forged-admin".into()),
                extra: [("to".into(), target.into())].into(),
                ..Default::default()
            },
            body: serde_json::to_string(&turn).unwrap(),
        };
        assert_eq!(
            mesh_http::action_for_envelope(&env, "edge"),
            Some(Action::Capability("llm.egress".into()))
        );
        let sealed = cache
            .seal_for(
                &board,
                &cert,
                &pq.cert,
                &pq.verifier,
                &serde_json::to_vec(&env).unwrap(),
            )
            .unwrap();
        let frame = RelayFrame::SealedDeliver {
            from_node: "board".into(),
            to_node: "edge".into(),
            sealed: Box::new(sealed),
        };
        ws.send(Message::text(serde_json::to_string(&frame).unwrap()))
            .await
            .unwrap();
        let reply = loop {
            f.gateway.step_once();
            tokio::select! {
                frame = ws.next() => break frame.unwrap().unwrap(),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        };
        let RelayFrame::SealedReply { sealed, .. } =
            serde_json::from_str(reply.to_text().unwrap()).unwrap()
        else {
            panic!("expected sealed reply")
        };
        let (plain, _) = cache
            .open_from(&board, "board", "edge", &sealed, &pq.verifier)
            .unwrap();
        let response: MaildirEnvelope = serde_json::from_slice(&plain).unwrap();
        assert_eq!(response.headers.in_reply_to, env.headers.message_id);
        if i == 2 {
            assert_eq!(response.headers.exit_code, Some(77));
            continue;
        }
        assert_eq!(response.headers.exit_code, Some(0));
        let body: EgressChatResponse = serde_json::from_str(&response.body).unwrap();
        assert_eq!(body.owner_node, "edge");
        assert_eq!(body.output["caller"], "board");
        assert_eq!(body.output["count"], i);
    }
    assert_eq!(provider.0.load(Ordering::SeqCst), 2);
}
