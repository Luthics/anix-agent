//! A blind relay fixture exposes the actual protocol response to a cached-key
//! request. A timeout or reconnect must never count as evidence of rejection.

use std::{sync::Arc, time::Duration};

use anix_hive::{DaemonConfig, HiveGateway, mesh_http, relay::RelayFrame};
use futures_util::{SinkExt, StreamExt};
use hive_auth::{IdentityStore, NodeIdentity, NodeRole, PqServerConfig, RelaySessionCache};
use http_body_util::{BodyExt, Empty};
use hyper::{Request, body::Bytes};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn crl_push_rejects_next_request_on_live_direct_and_relay_sessions() {
    tokio::time::timeout(Duration::from_secs(20), exercise_sessions())
        .await
        .expect("expected an explicit relay rekey and direct connection rejection");
}

async fn exercise_sessions() {
    let root = std::env::temp_dir().join(format!("active-crl-{}", uuid::Uuid::new_v4()));
    let store = IdentityStore::new(root.join("identity"));
    let (mut admin, _, target_cert) = store.bootstrap_or_load_admin("target", None).unwrap();
    let phone = Arc::new(NodeIdentity::generate());
    let issue = |admin: &mut hive_auth::AdminAuthority, name: &str| {
        admin
            .issue_node_cert(
                name,
                NodeRole::Worker,
                vec![],
                phone.signing.public_key(),
                phone.kem.public_key(),
                3600,
            )
            .unwrap()
            .0
    };
    // Two names and serials for one signing key: only a fingerprint match
    // can invalidate the session authenticated with the second certificate.
    let _old = issue(&mut admin, "old-phone");
    let cert = issue(&mut admin, "phone");
    let sender = PqServerConfig::new(
        phone,
        Arc::new(cert),
        Arc::new(store.load_verifier().unwrap()),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = HiveGateway::open(DaemonConfig {
        node_id: "target".into(),
        inbox_dir: root.join("inbox"),
        listen_addr: Some("127.0.0.1:0".into()),
        relay_url: Some(format!("http://{}", listener.local_addr().unwrap())),
        identity_dir: Some(store.dir().to_owned()),
        ..Default::default()
    })
    .unwrap();
    let addr = gateway.mesh_local_addr().unwrap();
    let shared = gateway.mesh_shared().unwrap();
    let target = shared.pq_config().unwrap();

    // Keep the exact socket. No pool retry, reconnect, or second handshake.
    let stream = hive_auth::connect_pq_async(TcpStream::connect(addr).await.unwrap(), &sender)
        .await
        .unwrap();
    let (mut http, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = || {
        Request::get("/v1/crl")
            .header("host", "target")
            .body(Empty::<Bytes>::new())
            .unwrap()
    };
    let response = http.send_request(request()).await.unwrap();
    assert_eq!(response.status(), 200);
    response.into_body().collect().await.unwrap();
    http.ready().await.unwrap();

    // Drive the gateway's actual relay receive loop over one WebSocket.
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let directory = json!({"type":"directory","peers":[{"node_id":"phone","cert": &*sender.cert}]});
    ws.send(Message::text(directory.to_string())).await.unwrap();
    let cache = RelaySessionCache::new();
    let payload = json!({
        "kind": "http_request", "req_id": "read", "method": "GET",
        "path_and_query": "/_hive/topology", "headers": [], "body_b64": ""
    })
    .to_string();
    let seal = || {
        cache
            .seal_for(
                &sender.identity,
                &sender.cert,
                &target_cert,
                &sender.verifier,
                payload.as_bytes(),
            )
            .unwrap()
    };
    let frame = |sealed| {
        Message::text(
            serde_json::to_string(&RelayFrame::SealedTunnel {
                from_node: "phone".into(),
                to_node: "target".into(),
                sealed: Box::new(sealed),
            })
            .unwrap(),
        )
    };
    let first = seal();
    let key = first.key_id.clone();
    ws.send(frame(first)).await.unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    let RelayFrame::SealedTunnel { sealed, .. } =
        serde_json::from_str(reply.to_text().unwrap()).unwrap()
    else {
        panic!("expected a sealed topology response");
    };
    let (plain, _) = cache
        .open_from(
            &sender.identity,
            "phone",
            "target",
            &sealed,
            &sender.verifier,
        )
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&plain).unwrap()["status"],
        200
    );

    // Sign offline. Push via a separate authenticated connection and wait for
    // the HTTP acknowledgement before sending either subsequent request.
    let crl = admin.revoke_node("old-phone").unwrap().crl;
    assert!(
        !crl.payload
            .revoked_serials
            .contains(&sender.cert.payload.serial)
    );
    assert_eq!(crl.payload.revoked_nodes, ["old-phone"]);
    let rev = crl.payload.rev;
    tokio::task::spawn_blocking(move || {
        mesh_http::push_crl_to_peer(&addr.to_string(), &target, None, &crl).unwrap();
    })
    .await
    .unwrap();
    assert_eq!(store.load_crl().unwrap().payload.rev, rev);

    let next = seal();
    assert_eq!(next.key_id, key);
    assert!(next.init.is_none());
    ws.send(frame(next)).await.unwrap();
    let rejected = ws.next().await.unwrap().unwrap();
    assert!(
        matches!(serde_json::from_str::<RelayFrame>(rejected.to_text().unwrap()).unwrap(),
        RelayFrame::RekeyRequest {from_node, to_node} if from_node == "target" && to_node == "phone")
    );
    assert!(http.send_request(request()).await.is_err());
    assert!(shared.relay_client().unwrap().is_connected());

    shared.relay_client().unwrap().shutdown();
    drop(gateway);
    let _ = std::fs::remove_dir_all(root);
}
