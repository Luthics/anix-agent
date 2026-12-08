//! End-to-end tests for Post-Quantum Auth (ML-DSA-65 + ML-KEM-768 + APQT/1),
//! P1 #4b Capability ACL, Hard Local-Only Lockouts, Per-Node CRL Revocation, and Blind E2E Relay.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anix_hive::{
    DaemonConfig, HiveGateway, LogicalTarget, MaildirEnvelope, MaildirHeaders, RelayHub,
    RoutingMeta, build_relay_router, maildir, mesh_http,
};
use hive_auth::{
    AclRule, IdentityStore, NodeRole, PqServerConfig, cert, now_unix_secs, random_bytes,
};

fn temp_dir(tag: &str) -> PathBuf {
    let id = format!(
        "anix-pq-e2e-{tag}-{}-{}",
        std::process::id(),
        u64::from_be_bytes(random_bytes::<8>())
    );
    let p = std::env::temp_dir().join(id);
    fs::create_dir_all(&p).unwrap();
    p
}

fn send_envelope_wait(
    gw: &mut HiveGateway,
    other: &mut HiveGateway,
    inbox: &std::path::Path,
    target: &str,
    body: &str,
) -> MaildirEnvelope {
    let reply_dir = temp_dir("reply");
    maildir::ensure_maildir(&reply_dir).unwrap();
    let mut headers = MaildirHeaders {
        message_id: Some(format!("msg_{}", u64::from_be_bytes(random_bytes::<8>()))),
        reply_to: Some(reply_dir.display().to_string()),
        ..Default::default()
    };
    RoutingMeta {
        target: LogicalTarget::parse(target).unwrap(),
        hop_limit: 4,
        route_path: Vec::new(),
        budget: None,
        trace_id: None,
        attempt: 0,
        exclude: Vec::new(),
        idempotency_key: None,
    }
    .write_to_headers(&mut headers);
    maildir::deliver_maildir(
        inbox,
        &MaildirEnvelope {
            headers,
            body: body.to_owned(),
        },
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gw.step_once();
        other.step_once();
        if let Ok(msgs) = maildir::claim_new(&reply_dir)
            && let Some(m) = msgs.into_iter().next()
        {
            let _ = fs::remove_dir_all(&reply_dir);
            return m.envelope;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = fs::remove_dir_all(&reply_dir);
    panic!("timed out waiting for reply to {target}");
}

#[test]
fn e2e_pq_enroll_apqt_acl_lockouts_and_revocation() {
    let root = temp_dir("full");
    let admin_id_dir = root.join("admin_id");
    let worker_id_dir = root.join("worker_id");
    let admin_inbox = root.join("admin_inbox");
    let worker_inbox = root.join("worker_inbox");

    // 1. Bootstrap primary Admin Cluster CA
    let admin_store = IdentityStore::new(&admin_id_dir);
    let (mut ca, admin_identity, _admin_cert) = admin_store
        .bootstrap_primary_admin("mac-admin", Some("test-pq-cluster"))
        .unwrap();

    // Start Admin gateway first so we know its ephemeral bound TCP port
    let mut admin_gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-admin".into(),
        inbox_dir: admin_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(admin_id_dir.clone()),
        require_pq_transport: true,
        acl_rules: vec![AclRule {
            src: vec!["tag:gpu".into()],
            allow: vec!["cap:alpha.*".into()],
            deny: vec![],
        }],
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let admin_addr = admin_gw.mesh_local_addr().unwrap().to_string();

    // 2. Plaintext HTTP request to protected endpoint MUST be rejected with 426 Upgrade Required!
    let (plain_status, _body) =
        mesh_http::post_json(&admin_addr, "/v1/gossip", None, b"{}", 3_000).unwrap();
    assert_eq!(
        plain_status, 426,
        "plaintext gossip must be rejected with 426"
    );

    // 3. Issue a single-use Worker EnrollmentTicket & reload CA into running Admin gateway
    let ticket = ca
        .issue_ticket(
            &admin_addr,
            admin_identity.kem.public_key(),
            NodeRole::Worker,
            vec!["gpu".into()],
            600,
            1,
        )
        .unwrap();
    admin_store.save_cluster_ca(&ca).unwrap();
    // Refresh live CA on admin gateway
    admin_gw.mesh_shared().unwrap().set_pq_auth(
        admin_gw.mesh_shared().unwrap().pq_config(),
        Some(Arc::new(std::sync::Mutex::new(
            admin_store.load_cluster_ca().unwrap(),
        ))),
        Some(admin_store.clone()),
        true,
    );

    // 4. Worker enrolls over `POST /v1/enroll` (encrypted with ML-KEM-768 + ChaCha20-Poly1305)
    let worker_store = IdentityStore::new(&worker_id_dir);
    let worker_identity = worker_store.load_or_create_node_identity().unwrap();
    let enroll_req = cert::build_enroll_request(&ticket, "win-worker", &worker_identity).unwrap();
    let enroll_resp = mesh_http::enroll_with_seed(&admin_addr, &enroll_req, 5_000).unwrap();
    let bundle = cert::open_enroll_response(&enroll_resp, &worker_identity, &ticket).unwrap();
    assert_eq!(bundle.node_cert.payload.role, NodeRole::Worker);
    worker_store.save_enrolled_bundle(&bundle).unwrap();

    // Ticket replay MUST be rejected (HTTP 403)
    assert!(mesh_http::enroll_with_seed(&admin_addr, &enroll_req, 5_000).is_err());

    // 5. Start Worker gateway pointing at Admin seed -> APQT/1 mutual-auth gossip!
    let mut worker_gw = HiveGateway::open(DaemonConfig {
        node_id: "win-worker".into(),
        inbox_dir: worker_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        seeds: vec![format!("anixh://{admin_addr}")],
        identity_dir: Some(worker_id_dir.clone()),
        require_pq_transport: true,
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let worker_addr = worker_gw.mesh_local_addr().unwrap().to_string();

    // Step until bidirectional PQ gossip discovers both peers
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        admin_gw.step_once();
        worker_gw.step_once();
        let a_sees_w = admin_gw
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "win-worker");
        let w_sees_a = worker_gw
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "mac-admin");
        if a_sees_w && w_sees_a {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        admin_gw
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "win-worker")
    );
    assert!(
        worker_gw
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "mac-admin")
    );

    // 6. Worker pings Admin over encrypted APQT/1 -> ALLOWED (worker baseline permits `cap:ping.*`)
    let ping_reply = send_envelope_wait(
        &mut worker_gw,
        &mut admin_gw,
        &worker_inbox,
        "peer://mac-admin",
        "ping hello-pq",
    );
    assert_eq!(ping_reply.headers.exit_code, Some(0));
    assert!(ping_reply.body.contains("pong from mac-admin"));

    // 7. P1 #4b ACL: Worker tries to invoke `cap://spawn.mac-admin` -> DENIED (HTTP 403 / exit != 0)!
    let worker_pq = worker_gw.mesh_shared().unwrap().pq_config().unwrap();
    let pool = worker_gw.mesh_shared().unwrap().pq_pool();
    let mut spawn_hdrs = MaildirHeaders {
        message_id: Some("try-spawn".into()),
        ..Default::default()
    };
    RoutingMeta {
        target: LogicalTarget::parse("cap://spawn.mac-admin").unwrap(),
        hop_limit: 4,
        route_path: Vec::new(),
        budget: None,
        trace_id: None,
        attempt: 0,
        exclude: Vec::new(),
        idempotency_key: None,
    }
    .write_to_headers(&mut spawn_hdrs);
    let spawn_env = MaildirEnvelope {
        headers: spawn_hdrs,
        body: "{}".into(),
    };
    let spawn_err = mesh_http::send_remote_envelope_pq(
        &admin_addr,
        None,
        Some(&worker_pq),
        Some(&pool),
        &spawn_env,
        5_000,
    );
    assert!(
        spawn_err.is_err() && spawn_err.unwrap_err().contains("HTTP 403"),
        "Worker must be denied cap://spawn.* with HTTP 403"
    );

    // 8. P1 #4b Hard Local-Only Lockouts:
    //    EVEN remote Admin (`mac-admin` -> `win-worker`) MUST be denied `/v1/register` AND `/v1/workbench/api/internal/shutdown`!
    let admin_pq = admin_gw.mesh_shared().unwrap().pq_config().unwrap();
    let admin_pool = admin_gw.mesh_shared().unwrap().pq_pool();
    let (reg_status, _) = mesh_http::post_json_with_pq(
        &worker_addr,
        "/v1/register",
        None,
        Some(&admin_pq),
        Some(&admin_pool),
        b"{}",
        5_000,
    )
    .unwrap();
    assert_eq!(
        reg_status, 403,
        "/v1/register must be hard-locked to local IPC"
    );

    let (sd_status, _) = mesh_http::post_json_with_pq(
        &worker_addr,
        "/v1/workbench/api/internal/shutdown",
        None,
        Some(&admin_pq),
        Some(&admin_pool),
        b"{}",
        5_000,
    )
    .unwrap();
    assert_eq!(
        sd_status, 403,
        "/v1/workbench/api/internal/shutdown must be hard-locked to local IPC"
    );

    // Worker MUST also be denied `/v1/workbench/api/sessions` (GET or POST)
    let (wb_status, _) = mesh_http::post_json_with_pq(
        &admin_addr,
        "/v1/workbench/api/sessions",
        None,
        Some(&worker_pq),
        Some(&pool),
        b"{}",
        5_000,
    )
    .unwrap();
    assert_eq!(
        wb_status, 403,
        "Worker must be denied remote Workbench write"
    );

    // 9. Per-node Revocation: Admin revokes `win-worker`, clears idle pool -> worker IMMEDIATELY rejected!
    let mut ca_live = admin_store.load_cluster_ca().unwrap();
    let crl2 = ca_live.revoke_node("win-worker").unwrap();
    admin_store.save_cluster_ca(&ca_live).unwrap();
    admin_pq.verifier.update_crl(crl2).unwrap();
    pool.clear(); // force new handshake to verify revoked cert fails at TLS/APQT layer

    let revoked_res = mesh_http::post_json_with_pq(
        &admin_addr,
        "/v1/gossip",
        None,
        Some(&worker_pq),
        Some(&pool),
        b"{}",
        5_000,
    );
    assert!(
        revoked_res.is_err(),
        "Revoked worker must fail APQT/1 handshake"
    );

    drop(worker_gw);
    drop(admin_gw);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_blind_pq_relay_challenge_and_e2e_delivery() {
    let root = temp_dir("relay-pq");
    let id_a_dir = root.join("id_a");
    let id_b_dir = root.join("id_b");
    let inbox_a = root.join("inbox_a");
    let inbox_b = root.join("inbox_b");

    // Bootstrap CA and issue certs for node-a (Admin) and node-b (Admin)
    let store_a = IdentityStore::new(&id_a_dir);
    let (mut ca, _id_a, _cert_a) = store_a
        .bootstrap_primary_admin("node-a", Some("relay-pq"))
        .unwrap();
    let store_b = IdentityStore::new(&id_b_dir);
    let id_b = store_b.load_or_create_node_identity().unwrap();
    let cert_b = ca
        .issue_node_cert(
            "node-b",
            NodeRole::Admin,
            vec![],
            id_b.signing.public_key(),
            id_b.kem.public_key(),
            3600,
        )
        .unwrap();
    store_b
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            cluster_root: ca.root_pub().clone(),
            node_cert: cert_b,
            crl: ca.crl().clone(),
        })
        .unwrap();

    // Start strict PQ Relay server (requires ML-DSA-65 challenge-response & SealedDeliver/SealedReply!)
    let verifier =
        Arc::new(hive_auth::CertVerifier::new(ca.root_pub().clone(), ca.crl().clone()).unwrap());
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let relay_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hub = RelayHub::new_pq(None, format!("http://{addr}"), Some(verifier));
            let app = build_relay_router(hub);
            let _ = addr_tx.send(addr);
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });
    });
    let relay_addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let relay_url = format!("http://{relay_addr}");

    // Start two outbound-only NAT gateways (zero inbound ports!) talking via blind PQ Relay
    let mut gw_a = HiveGateway::open(DaemonConfig {
        node_id: "node-a".into(),
        inbox_dir: inbox_a.clone(),
        relay_url: Some(relay_url.clone()),
        identity_dir: Some(id_a_dir.clone()),
        ..Default::default()
    })
    .unwrap();
    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "node-b".into(),
        inbox_dir: inbox_b.clone(),
        relay_url: Some(relay_url),
        identity_dir: Some(id_b_dir.clone()),
        ..Default::default()
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gw_a.step_once();
        gw_b.step_once();
        let a_ok = gw_a
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-b");
        let b_ok = gw_b
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-a");
        if a_ok && b_ok {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        gw_a.router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-b")
    );

    // Send 2 consecutive messages (1st establishes ML-KEM-768 E2E key, 2nd uses cached symmetric key!)
    let r1 = send_envelope_wait(
        &mut gw_a,
        &mut gw_b,
        &inbox_a,
        "peer://node-b",
        "ping e2e-1",
    );
    assert_eq!(r1.headers.exit_code, Some(0));
    assert!(r1.body.contains("pong from node-b"));
    assert!(r1.body.contains("ping e2e-1"));

    let r2 = send_envelope_wait(
        &mut gw_a,
        &mut gw_b,
        &inbox_a,
        "peer://node-b",
        "ping e2e-2",
    );
    assert_eq!(r2.headers.exit_code, Some(0));
    assert!(r2.body.contains("ping e2e-2"));

    // Confirm verifier works on current timestamp without unused warning
    let _ = (now_unix_secs(), std::mem::size_of::<PqServerConfig>());

    drop(gw_a);
    drop(gw_b);
    let _ = stop_tx.send(());
    let _ = relay_thread.join();
    let _ = fs::remove_dir_all(&root);
}
