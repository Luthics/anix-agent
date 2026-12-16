//! Real engine approval socket and PQ relay client, with a loopback phone fixture.
use super::*;
use crate::{HitlApprovalBridge, HitlError};
use anix_hive::{
    DaemonConfig, HiveGateway, MaildirEnvelope, MaildirHeaders, RelayFrame,
    hive_auth::{AclRule, IdentityStore, NodeIdentity, NodeRole, RelaySessionCache},
};
use futures_util::{SinkExt, StreamExt};
use hive_wire::hitl::{
    HitlDecision, HitlPairingRegistration, HitlSignedChallenge, HitlSignedReceipt,
};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
};
use tokio_tungstenite::tungstenite::Message;
use workbench_core::approve::ApprovalRequestWire;
use workbench_proto::ApprovalPolicy;

#[tokio::test]
async fn sealed_approval_resolves_engine_and_rejects_replay_after_restart() {
    tokio::time::timeout(Duration::from_secs(20), exercise())
        .await
        .unwrap();
}

async fn exercise() {
    let root = std::env::temp_dir().join(format!("hitl-{}", Uuid::new_v4()));
    let store = IdentityStore::new(root.join("identity"));
    let (mut admin, _, host_cert) = store.bootstrap_or_load_admin("host", None).unwrap();
    let phone = NodeIdentity::generate();
    let cert = admin
        .issue_node_cert(
            "phone",
            NodeRole::Worker,
            vec![],
            phone.signing.public_key(),
            phone.kem.public_key(),
            3600,
        )
        .unwrap()
        .0;
    let verifier = store.load_verifier().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = HiveGateway::open(DaemonConfig {
        node_id: "host".into(),
        listen_addr: Some("127.0.0.1:0".into()),
        inbox_dir: root.join("inbox"),
        relay_url: Some(format!("http://{}", listener.local_addr().unwrap())),
        identity_dir: Some(store.dir().to_owned()),
        acl_rules: vec![AclRule {
            src: vec!["node:phone".into()],
            dst: vec![],
            allow: vec!["hitl:resolve".into()],
            deny: vec![],
        }],
        ..Default::default()
    })
    .unwrap();
    let mesh = gw.mesh_shared().unwrap();
    let relay = mesh.relay_client().unwrap();
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    ws.send(Message::text(
        serde_json::json!({"type":"directory","peers":[
            {"node_id":"phone","cert":cert}, {"node_id":"wrong","cert":cert}
        ]})
        .to_string(),
    ))
    .await
    .unwrap();
    while !relay.has_peer("phone") {
        tokio::task::yield_now().await;
    }
    assert!(!relay.has_peer("wrong"));
    let cache = RelaySessionCache::new();
    let owner = SigningKey::from_slice(&[7; 32]).unwrap();
    let registration = HitlPairingRegistration {
        public_key_sec1: owner
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec(),
    };
    let open = || {
        HitlApprovalBridge::open(
            mesh.pq_config().unwrap().verifier.clone(),
            "host".into(),
            60,
            root.join("pairings"),
        )
        .unwrap()
    };
    let caller = verifier
        .verify_cert(&cert, anix_hive::hive_auth::now_unix_secs())
        .unwrap()
        .caller;
    let id = open().register_owner(&cert, &registration).unwrap();
    let mut previous = None;
    for decision in [HitlDecision::AllowOnce, HitlDecision::Deny] {
        let bridge = Arc::new(open());
        if let Some(ref old) = previous {
            assert_eq!(
                bridge.verify_and_consume(&caller, old).unwrap_err(),
                HitlError::UnknownApproval
            );
        }
        let engine = WorkbenchEngine::start(EngineConfig {
            cwd: root.clone(),
            anix_bin: Some("/usr/bin/true".into()),
            acp_bin: None,
            config_file: None,
            base_shell: None,
            sandbox: None,
            mode: Some(ApprovalPolicy::Ask),
        })
        .unwrap();
        let task = bridge
            .clone()
            .start_delivery(engine.clone(), mesh.clone(), "phone".into());
        let sock = engine
            .inner
            .lock()
            .unwrap()
            .host
            .approval_server
            .as_ref()
            .unwrap()
            .socket_path()
            .to_owned();
        let mut client = UnixStream::connect(sock).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let action = ApprovalRequestWire {
            worker_id: "worker".into(),
            session_id: Some(engine.host_info().active_session_id),
            cmd: "example-command --ask".into(),
            cwd: "/private".into(),
            editable: true,
        };
        writeln!(client, "{}", serde_json::to_string(&action).unwrap()).unwrap();

        let message = ws.next().await.unwrap().unwrap();
        let RelayFrame::SealedDeliver {
            from_node,
            to_node,
            sealed,
        } = serde_json::from_str(message.to_text().unwrap()).unwrap()
        else {
            panic!("expected sealed request")
        };
        assert_eq!((&*from_node, &*to_node), ("host", "phone"));
        let (plain, _) = cache
            .open_from(&phone, "phone", "host", &sealed, &verifier)
            .unwrap();
        let envelope: MaildirEnvelope = serde_json::from_slice(&plain).unwrap();
        assert_eq!(envelope.headers.extra["to"], "cap://hitl.phone");
        let signed: HitlSignedChallenge = serde_json::from_str(&envelope.body).unwrap();
        let challenge = signed.challenge;
        assert_eq!(
            challenge.raw_payload,
            serde_json::to_string(&action).unwrap()
        );
        assert_eq!(
            challenge.raw_payload_sha256[..],
            Sha256::digest(&challenge.raw_payload)[..]
        );
        let pk = host_cert.signing_public_key().unwrap();
        pk.verify_domain_b64(
            HitlSignedChallenge::DOMAIN,
            &challenge.host_transcript("phone"),
            &signed.signature_b64,
        )
        .unwrap();
        assert!(
            pk.verify_domain_b64(
                HitlSignedChallenge::DOMAIN,
                &challenge.host_transcript("other"),
                &signed.signature_b64
            )
            .is_err()
        );
        let signature: Signature = owner.sign(&challenge.signing_transcript(decision));
        let receipt = HitlSignedReceipt {
            approval_id: challenge.approval_id,
            challenge_nonce: challenge.challenge_nonce,
            raw_payload_sha256: challenge.raw_payload_sha256,
            decision,
            signer_key_id: id,
            signature_der: signature.to_der().as_bytes().to_vec(),
        };
        let reply = MaildirEnvelope {
            headers: MaildirHeaders {
                in_reply_to: envelope.headers.message_id,
                ..Default::default()
            },
            body: serde_json::to_string(&receipt).unwrap(),
        };
        let sealed = cache
            .seal_for(
                &phone,
                &cert,
                &host_cert,
                &verifier,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        let frame = RelayFrame::SealedReply {
            from_node: to_node,
            to_node: from_node,
            sealed: Box::new(sealed),
        };
        ws.send(Message::text(serde_json::to_string(&frame).unwrap()))
            .await
            .unwrap();
        let response = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            BufReader::new(client).read_line(&mut line).unwrap();
            serde_json::from_str::<ApprovalResponseWire>(&line).unwrap()
        })
        .await
        .unwrap();
        match decision {
            HitlDecision::AllowOnce => {
                assert_eq!(response, ApprovalResponseWire::Allow { cmd: action.cmd })
            }
            HitlDecision::Deny => assert!(matches!(response, ApprovalResponseWire::Deny { .. })),
        }
        assert_eq!(
            bridge.verify_and_consume(&caller, &receipt).unwrap_err(),
            HitlError::AlreadyConsumed
        );
        previous = Some(receipt);
        task.abort();
        let _ = task.await;
        engine.shutdown();
    }
    relay.shutdown();
    drop(gw);
    std::fs::remove_dir_all(root).unwrap();
}
