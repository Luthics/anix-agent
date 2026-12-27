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

    // 1. Bootstrap founding Admin in Leaderless TrustRing
    let admin_store = IdentityStore::new(&admin_id_dir);
    let (mut auth, _admin_identity, _admin_cert) = admin_store
        .bootstrap_or_load_admin("mac-admin", Some("test-pq-cluster"))
        .unwrap();

    // Start Admin gateway first so we know its ephemeral bound TCP port
    let mut admin_gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-admin".into(),
        inbox_dir: admin_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(admin_id_dir.clone()),
        acl_rules: vec![AclRule {
            src: vec!["tag:gpu".into()],
            dst: vec![],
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

    // 3. Issue a single-use Worker EnrollmentTicket & reload AdminAuthority into running Admin gateway
    let ticket = auth
        .issue_ticket(
            &admin_addr,
            None,
            NodeRole::Worker,
            vec!["gpu".into()],
            600,
            1,
        )
        .unwrap();
    admin_store.save_admin_authority(&auth).unwrap();
    // Refresh live AdminAuthority on admin gateway
    let pq_cfg_live = admin_gw.mesh_shared().unwrap().pq_config().unwrap();
    let reloaded_auth = admin_store
        .load_admin_authority(
            Arc::clone(&pq_cfg_live.identity),
            &pq_cfg_live.cert,
            Arc::clone(&pq_cfg_live.verifier),
        )
        .unwrap()
        .unwrap();
    admin_gw.mesh_shared().unwrap().set_pq_auth(
        Some(pq_cfg_live),
        Some(Arc::new(std::sync::Mutex::new(reloaded_auth))),
        Some(admin_store.clone()),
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

    // 9. Per-node Revocation: Live Admin revocation must reject the worker on its existing pool.
    {
        let auth_arc = admin_gw.mesh_shared().unwrap().admin_authority().unwrap();
        let mut auth_live = auth_arc.lock().unwrap();
        auth_live.revoke_node("win-worker").unwrap();
        admin_store.save_admin_authority(&auth_live).unwrap();
    }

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

    // Bootstrap TrustRing and issue certs for node-a (Admin) and node-b (Admin)
    let store_a = IdentityStore::new(&id_a_dir);
    let (mut auth, _id_a, _cert_a) = store_a
        .bootstrap_or_load_admin("node-a", Some("relay-pq"))
        .unwrap();
    let store_b = IdentityStore::new(&id_b_dir);
    let id_b = store_b.load_or_create_node_identity().unwrap();
    let (cert_b, _) = auth
        .issue_node_cert(
            "node-b",
            NodeRole::Admin,
            vec![],
            id_b.signing.public_key(),
            id_b.kem.public_key(),
            3600,
        )
        .unwrap();
    store_a.save_admin_authority(&auth).unwrap();
    store_b
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: auth.trust_chain(),
            node_cert: cert_b,
            crl: auth.crl(),
            policy: None,
        })
        .unwrap();

    // Start strict PQ Relay server (requires ML-DSA-65 challenge-response & SealedDeliver/SealedReply!)
    let verifier = Arc::new(hive_auth::CertVerifier::new(auth.trust_chain(), auth.crl()).unwrap());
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

#[test]
fn e2e_signed_policy_exec_and_untrusted_notify_inbox() {
    let root = temp_dir("policy-exec-notify");
    let dev_id_dir = root.join("id-dev");
    let builder_id_dir = root.join("id-builder");
    let debug_id_dir = root.join("id-debug");
    let dev_inbox = root.join("inbox-dev");
    let builder_inbox = root.join("inbox-builder");
    let debug_inbox = root.join("inbox-debug");

    // 1. Bootstrap TrustRing with 3-tier roles & tags:
    //    - mac-dev:     admin  + tag:dev
    //    - win-builder: worker + tag:builder
    //    - test-debug:  worker + tag:debug
    let dev_store = IdentityStore::new(&dev_id_dir);
    let (mut auth, dev_identity, _) = dev_store
        .bootstrap_or_load_admin("mac-dev", Some("three-tier-cluster"))
        .unwrap();
    // Re-issue dev cert carrying `tag:dev`
    let (dev_cert, _) = auth
        .issue_node_cert(
            "mac-dev",
            NodeRole::Admin,
            vec!["dev".into()],
            dev_identity.signing.public_key(),
            dev_identity.kem.public_key(),
            86_400,
        )
        .unwrap();
    dev_store.save_admin_authority(&auth).unwrap();
    dev_store
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: auth.trust_chain(),
            node_cert: dev_cert,
            crl: auth.crl(),
            policy: None,
        })
        .unwrap();

    let builder_store = IdentityStore::new(&builder_id_dir);
    let builder_identity = builder_store.load_or_create_node_identity().unwrap();
    let (builder_cert, _) = auth
        .issue_node_cert(
            "win-builder",
            NodeRole::Worker,
            vec!["builder".into()],
            builder_identity.signing.public_key(),
            builder_identity.kem.public_key(),
            86_400,
        )
        .unwrap();
    builder_store
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: auth.trust_chain(),
            node_cert: builder_cert,
            crl: auth.crl(),
            policy: None,
        })
        .unwrap();

    let debug_store = IdentityStore::new(&debug_id_dir);
    let debug_identity = debug_store.load_or_create_node_identity().unwrap();
    let (debug_cert, _) = auth
        .issue_node_cert(
            "test-debug",
            NodeRole::Worker,
            vec!["debug".into()],
            debug_identity.signing.public_key(),
            debug_identity.kem.public_key(),
            86_400,
        )
        .unwrap();
    debug_store
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: auth.trust_chain(),
            node_cert: debug_cert,
            crl: auth.crl(),
            policy: None,
        })
        .unwrap();

    let mut dev_gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-dev".into(),
        inbox_dir: dev_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(dev_id_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let dev_addr = dev_gw.mesh_local_addr().unwrap().to_string();

    let mut builder_gw = HiveGateway::open(DaemonConfig {
        node_id: "win-builder".into(),
        inbox_dir: builder_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        seeds: vec![format!("anixh://{dev_addr}")],
        identity_dir: Some(builder_id_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let builder_addr = builder_gw.mesh_local_addr().unwrap().to_string();

    let mut debug_gw = HiveGateway::open(DaemonConfig {
        node_id: "test-debug".into(),
        inbox_dir: debug_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        seeds: vec![format!("anixh://{dev_addr}")],
        identity_dir: Some(debug_id_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();

    // Wait for mesh discovery
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        dev_gw.step_once();
        builder_gw.step_once();
        debug_gw.step_once();
        if dev_gw
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "win-builder")
            && dev_gw
                .router()
                .peer_states()
                .iter()
                .any(|p| p.card.id == "test-debug")
            && debug_gw
                .router()
                .peer_states()
                .iter()
                .any(|p| p.card.id == "mac-dev")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // 2. Sign cluster-wide SignedPolicy with `dst` selectors on dev admin and push to peers over APQT/1!
    let policy = auth
        .sign_policy(vec![
            AclRule {
                src: vec!["tag:dev".into()],
                dst: vec!["tag:dev".into(), "tag:builder".into()],
                allow: vec![
                    "cap:*".into(),
                    "workbench:read".into(),
                    "workbench:write".into(),
                ],
                deny: vec![],
            },
            AclRule {
                src: vec!["tag:debug".into()],
                dst: vec!["tag:dev".into()],
                allow: vec!["cap:notify*".into()],
                deny: vec![],
            },
        ])
        .unwrap();
    let dev_pq = dev_gw.mesh_shared().unwrap().pq_config().unwrap();
    dev_pq.verifier.update_policy(policy.clone()).unwrap();
    dev_gw.mesh_shared().unwrap().refresh_effective_acl();
    mesh_http::push_policy_to_peer(&builder_addr, &dev_pq, None, &policy).unwrap();
    assert_eq!(
        builder_gw
            .mesh_shared()
            .unwrap()
            .pq_config()
            .unwrap()
            .verifier
            .policy_rev(),
        1
    );

    // 3. Dev -> Builder: `cap://exec.win-builder` SUCCEEDS and returns command stdout!
    let exec_reply = send_envelope_wait(
        &mut dev_gw,
        &mut builder_gw,
        &dev_inbox,
        "cap://exec.win-builder",
        r#"{"cmd":"echo pq-build-ok","timeout_sec":30}"#,
    );
    assert_eq!(exec_reply.headers.exit_code, Some(0));
    let exec_json: serde_json::Value = serde_json::from_str(&exec_reply.body).unwrap();
    assert_eq!(exec_json["ok"], true);
    assert!(
        exec_json["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("pq-build-ok"),
        "expected pq-build-ok in stdout, got: {}",
        exec_reply.body
    );

    // 4. Builder -> Dev: `cap://exec.mac-dev` MUST BE DENIED (403)!
    let builder_pq = builder_gw.mesh_shared().unwrap().pq_config().unwrap();
    let builder_exec_attempt = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("b-exec-1".into()),
            extra: [("to".into(), "cap://exec.mac-dev".into())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
        body: r#"{"cmd":"whoami"}"#.into(),
    };
    let builder_err = mesh_http::send_remote_envelope_pq(
        &dev_addr,
        None,
        Some(&builder_pq),
        None,
        &builder_exec_attempt,
        5_000,
    )
    .unwrap_err();
    assert!(
        builder_err.contains("403"),
        "builder must be denied cap:exec on dev, got: {builder_err}"
    );

    // 5. Debug -> Dev: `cap://notify.mac-dev` SUCCEEDS & lands in passive human inbox with verified provenance!
    let notify_reply = send_envelope_wait(
        &mut debug_gw,
        &mut dev_gw,
        &debug_inbox,
        "cap://notify.mac-dev",
        r#"{"title":"Test env 500","severity":"warn","body":"Root cause found on test host"}"#,
    );
    assert_eq!(
        notify_reply.headers.exit_code,
        Some(0),
        "notify_reply body: {}",
        notify_reply.body
    );
    let inbox = dev_gw.mesh_shared().unwrap().notifications().list(true);
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].from_node, "test-debug");
    assert_eq!(inbox[0].trust, "untrusted_report");
    assert_eq!(inbox[0].title, "Test env 500");

    // 6. Debug -> Dev: `cap://exec.mac-dev` MUST BE DENIED (403) — cannot control dev!
    let debug_pq = debug_gw.mesh_shared().unwrap().pq_config().unwrap();
    let debug_exec_attempt = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("d-exec-1".into()),
            extra: [("to".into(), "cap://exec.mac-dev".into())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
        body: r#"{"cmd":"rm -rf /"}"#.into(),
    };
    let debug_err = mesh_http::send_remote_envelope_pq(
        &dev_addr,
        None,
        Some(&debug_pq),
        None,
        &debug_exec_attempt,
        5_000,
    )
    .unwrap_err();
    assert!(
        debug_err.contains("403"),
        "debug agent must be denied cap:exec on dev, got: {debug_err}"
    );

    // 7. Debug -> Builder: `cap://notify.win-builder` MUST BE DENIED (403, dst restricted to tag:dev)!
    let debug_notify_builder = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("d-ntf-b".into()),
            extra: [("to".into(), "cap://notify.win-builder".into())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
        body: "hi builder".into(),
    };
    let debug_b_err = mesh_http::send_remote_envelope_pq(
        &builder_addr,
        None,
        Some(&debug_pq),
        None,
        &debug_notify_builder,
        5_000,
    )
    .unwrap_err();
    assert!(
        debug_b_err.contains("403"),
        "debug agent must be denied cap:notify on builder, got: {debug_b_err}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn e2e_blind_pq_relay_workbench_tunnel_and_config_admin_acl() {
    use axum::http::HeaderMap;
    use axum::routing::get;

    let root = temp_dir("relay-tunnel-acl");
    let id_admin_dir = root.join("id_admin");
    let id_worker_dir = root.join("id_worker");
    let id_nat_dir = root.join("id_nat");

    let store_admin = IdentityStore::new(&id_admin_dir);
    let (mut auth, _, _) = store_admin
        .bootstrap_or_load_admin("mac-admin", Some("relay-tunnel"))
        .unwrap();

    let enroll_role =
        |dir: &PathBuf, node_id: &str, role: NodeRole, auth: &mut hive_auth::AdminAuthority| {
            let st = IdentityStore::new(dir);
            let id = st.load_or_create_node_identity().unwrap();
            let (cert, _) = auth
                .issue_node_cert(
                    node_id,
                    role,
                    vec![],
                    id.signing.public_key(),
                    id.kem.public_key(),
                    3600,
                )
                .unwrap();
            (st, cert)
        };
    let (st_worker, cert_worker) =
        enroll_role(&id_worker_dir, "win-worker", NodeRole::Worker, &mut auth);
    let (st_nat, cert_nat) = enroll_role(&id_nat_dir, "nat-node", NodeRole::Admin, &mut auth);
    let final_chain = auth.trust_chain();
    let final_crl = auth.crl();
    store_admin.save_admin_authority(&auth).unwrap();
    st_worker
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: final_chain.clone(),
            node_cert: cert_worker,
            crl: final_crl.clone(),
            policy: None,
        })
        .unwrap();
    st_nat
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: final_chain.clone(),
            node_cert: cert_nat,
            crl: final_crl.clone(),
            policy: None,
        })
        .unwrap();

    // Start blind PQ Relay server.
    let verifier = Arc::new(hive_auth::CertVerifier::new(final_chain, final_crl).unwrap());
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

    // Start a mock local workbench UDS HTTP server for `nat-node` echoing `x-anix-verified-caller`.
    let wb_sock = PathBuf::from(format!(
        "/tmp/anix-wb-tunnel-{}.sock",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let _ = fs::remove_file(&wb_sock);
    let wb_sock_srv = wb_sock.clone();
    let (wb_ready_tx, wb_ready_rx) = std::sync::mpsc::channel();
    let (wb_stop_tx, wb_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let wb_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::UnixListener::bind(&wb_sock_srv).unwrap();
            let app = axum::Router::new().route(
                "/api/config/node",
                get(|headers: HeaderMap| async move {
                    let caller = headers
                        .get("x-anix-verified-caller")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_owned();
                    let role = headers
                        .get("x-anix-verified-role")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_owned();
                    axum::Json(serde_json::json!({ "ok": true, "caller": caller, "role": role }))
                }),
            );
            let _ = wb_ready_tx.send(());
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = wb_stop_rx.await;
                })
                .await;
        });
    });
    wb_ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // All three nodes are outbound-only NAT nodes (zero inbound TCP ports!).
    let mut gw_admin = HiveGateway::open(DaemonConfig {
        node_id: "mac-admin".into(),
        inbox_dir: root.join("inbox_admin"),
        relay_url: Some(relay_url.clone()),
        identity_dir: Some(id_admin_dir),
        ..Default::default()
    })
    .unwrap();
    let mut gw_worker = HiveGateway::open(DaemonConfig {
        node_id: "win-worker".into(),
        inbox_dir: root.join("inbox_worker"),
        relay_url: Some(relay_url.clone()),
        identity_dir: Some(id_worker_dir),
        ..Default::default()
    })
    .unwrap();
    let mut gw_nat = HiveGateway::open(DaemonConfig {
        node_id: "nat-node".into(),
        inbox_dir: root.join("inbox_nat"),
        relay_url: Some(relay_url.clone()),
        identity_dir: Some(id_nat_dir.clone()),
        ..Default::default()
    })
    .unwrap();
    gw_nat
        .mesh_shared()
        .expect("nat mesh_shared")
        .set_workbench_web_sock(wb_sock.clone());

    let admin_relay = gw_admin
        .mesh_shared()
        .unwrap()
        .relay_client()
        .expect("admin relay");
    let worker_relay = gw_worker
        .mesh_shared()
        .unwrap()
        .relay_client()
        .expect("worker relay");

    // Wait for Relay directory propagation.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gw_admin.step_once();
        gw_worker.step_once();
        gw_nat.step_once();
        if admin_relay.has_peer("nat-node") && worker_relay.has_peer("nat-node") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(admin_relay.has_peer("nat-node"));
    assert!(worker_relay.has_peer("nat-node"));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. Admin -> NAT node `/api/config/node` via Blind-E2E Relay MUST succeed & propagate verified caller + role!
    let admin_resp = rt
        .block_on(admin_relay.tunnel_http(
            "nat-node",
            "GET".into(),
            "/api/config/node".into(),
            vec![
                ("x-anix-verified-caller".into(), "spoofed".into()),
                ("x-anix-verified-role".into(), "worker".into()),
            ],
            Vec::new(),
            Duration::from_secs(10),
        ))
        .expect("admin relay tunnel");
    assert_eq!(admin_resp.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&admin_resp.body).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(
        body["caller"], "mac-admin",
        "spoofed header must be stripped and replaced with cryptographically verified caller"
    );
    assert_eq!(
        body["role"], "admin",
        "spoofed role header must be stripped and replaced with cryptographically verified PQ cert role"
    );

    // 2. Worker -> NAT node `/api/config/node` via Blind-E2E Relay MUST be denied (403)!
    let worker_resp = rt
        .block_on(worker_relay.tunnel_http(
            "nat-node",
            "GET".into(),
            "/api/config/node".into(),
            Vec::new(),
            Vec::new(),
            Duration::from_secs(10),
        ))
        .expect("worker relay tunnel response");
    assert_eq!(
        worker_resp.status, 403,
        "Worker must be denied Action::ConfigAdmin over Relay tunnel"
    );

    // 3. Restart `nat-node` (clearing its in-memory inbound Relay E2E session cache) while
    //    `mac-admin` stays connected -> `session_epoch` change must auto-rekey `mac-admin`!
    drop(gw_nat);
    let drop_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < drop_deadline && admin_relay.has_peer("nat-node") {
        gw_admin.step_once();
        std::thread::sleep(Duration::from_millis(40));
    }
    let mut gw_nat2 = HiveGateway::open(DaemonConfig {
        node_id: "nat-node".into(),
        inbox_dir: root.join("inbox_nat"),
        relay_url: Some(relay_url),
        identity_dir: Some(id_nat_dir),
        ..Default::default()
    })
    .unwrap();
    gw_nat2
        .mesh_shared()
        .expect("nat2 mesh_shared")
        .set_workbench_web_sock(wb_sock.clone());

    let rejoin_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < rejoin_deadline && !admin_relay.has_peer("nat-node") {
        gw_admin.step_once();
        gw_nat2.step_once();
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(admin_relay.has_peer("nat-node"));

    let post_restart_resp = rt
        .block_on(admin_relay.tunnel_http(
            "nat-node",
            "GET".into(),
            "/api/config/node".into(),
            Vec::new(),
            Vec::new(),
            Duration::from_secs(10),
        ))
        .expect("relay tunnel must auto-rekey and succeed immediately after peer restart");
    assert_eq!(post_restart_resp.status, 200);

    let _ = wb_stop_tx.send(());
    let _ = wb_thread.join();
    let _ = fs::remove_file(&wb_sock);
    let _ = stop_tx.send(());
    let _ = relay_thread.join();
    drop(gw_admin);
    drop(gw_worker);
    drop(gw_nat2);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_leaderless_multi_admin_founder_offline_and_revocation() {
    let root = temp_dir("leaderless-multi-admin");
    let id_a_dir = root.join("id-a");
    let id_b_dir = root.join("id-b");
    let id_c_dir = root.join("id-c");
    let id_d_dir = root.join("id-d");

    // 1. Founder `admin-a` bootstraps genesis TrustRing (epoch 1) and starts live gateway
    let store_a = IdentityStore::new(&id_a_dir);
    let _ = store_a
        .bootstrap_or_load_admin("admin-a", Some("hive-no-leader"))
        .unwrap();
    let gw_a = HiveGateway::open(DaemonConfig {
        node_id: "admin-a".into(),
        inbox_dir: root.join("inbox-a"),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_a_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let addr_a = gw_a.mesh_local_addr().unwrap().to_string();

    // 2. `admin-a` invites `admin-b` as peer-equal Admin over live `POST /v1/enroll` (epoch 1 -> 2)
    let tkt_b = {
        let auth_arc = gw_a.mesh_shared().unwrap().admin_authority().unwrap();
        let mut auth = auth_arc.lock().unwrap();
        let t = auth
            .issue_ticket(&addr_a, None, NodeRole::Admin, vec!["vps".into()], 600, 1)
            .unwrap();
        store_a.save_admin_authority(&auth).unwrap();
        t
    };
    let store_b = IdentityStore::new(&id_b_dir);
    let id_b = store_b.load_or_create_node_identity().unwrap();
    let req_b = cert::build_enroll_request(&tkt_b, "admin-b", &id_b).unwrap();
    let resp_b = mesh_http::enroll_with_seed(&addr_a, &req_b, 5_000).unwrap();
    let bundle_b = cert::open_enroll_response(&resp_b, &id_b, &tkt_b).unwrap();
    assert_eq!(bundle_b.trust_chain.epoch(), 2);
    store_b.save_enrolled_bundle(&bundle_b).unwrap();

    // Start `admin-b` live gateway (it automatically loads its own AdminAuthority!)
    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "admin-b".into(),
        inbox_dir: root.join("inbox-b"),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_b_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let addr_b = gw_b.mesh_local_addr().unwrap().to_string();
    assert!(
        gw_b.mesh_shared().unwrap().admin_authority().is_some(),
        "enrolled peer-equal Admin must automatically have live AdminAuthority"
    );

    // 3. FOUNDER `admin-a` DIES / GOES COMPLETELY OFFLINE!
    let pq_a = gw_a.mesh_shared().unwrap().pq_config().unwrap();
    drop(gw_a);

    // 4. While `admin-a` is dead, `admin-b` independently invites `worker-c` AND `admin-d`!
    let (tkt_c, tkt_d) = {
        let auth_arc = gw_b.mesh_shared().unwrap().admin_authority().unwrap();
        let mut auth = auth_arc.lock().unwrap();
        let tc = auth
            .issue_ticket(&addr_b, None, NodeRole::Worker, vec!["edge".into()], 600, 1)
            .unwrap();
        let td = auth
            .issue_ticket(
                &addr_b,
                None,
                NodeRole::Admin,
                vec!["backup".into()],
                600,
                1,
            )
            .unwrap();
        store_b.save_admin_authority(&auth).unwrap();
        (tc, td)
    };

    let store_c = IdentityStore::new(&id_c_dir);
    let id_c = store_c.load_or_create_node_identity().unwrap();
    let req_c = cert::build_enroll_request(&tkt_c, "worker-c", &id_c).unwrap();
    let resp_c = mesh_http::enroll_with_seed(&addr_b, &req_c, 5_000).unwrap();
    let bundle_c = cert::open_enroll_response(&resp_c, &id_c, &tkt_c).unwrap();
    store_c.save_enrolled_bundle(&bundle_c).unwrap();

    let store_d = IdentityStore::new(&id_d_dir);
    let id_d = store_d.load_or_create_node_identity().unwrap();
    let req_d = cert::build_enroll_request(&tkt_d, "admin-d", &id_d).unwrap();
    let resp_d = mesh_http::enroll_with_seed(&addr_b, &req_d, 5_000).unwrap();
    let bundle_d = cert::open_enroll_response(&resp_d, &id_d, &tkt_d).unwrap();
    assert_eq!(bundle_d.trust_chain.epoch(), 3);
    store_d.save_enrolled_bundle(&bundle_d).unwrap();

    // Start `worker-c` (at epoch 2!) and `admin-d` (at epoch 3) pointing at `admin-b`.
    let mut gw_c = HiveGateway::open(DaemonConfig {
        node_id: "worker-c".into(),
        inbox_dir: root.join("inbox-c"),
        listen_addr: Some("127.0.0.1:0".into()),
        seeds: vec![format!("anixh://{addr_b}")],
        identity_dir: Some(id_c_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();
    let mut gw_d = HiveGateway::open(DaemonConfig {
        node_id: "admin-d".into(),
        inbox_dir: root.join("inbox-d"),
        listen_addr: Some("127.0.0.1:0".into()),
        seeds: vec![format!("anixh://{addr_b}")],
        identity_dir: Some(id_d_dir.clone()),
        gossip_interval_ms: 200,
        ..Default::default()
    })
    .unwrap();

    // Wait for `worker-c` and `admin-d` to gossip with `admin-b`; `worker-c` auto-syncs to epoch 3!
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gw_b.step_once();
        gw_c.step_once();
        gw_d.step_once();
        let c_epoch = gw_c
            .mesh_shared()
            .unwrap()
            .pq_config()
            .unwrap()
            .verifier
            .ring_epoch();
        if c_epoch >= 3
            && gw_b
                .router()
                .peer_states()
                .iter()
                .any(|p| p.card.id == "worker-c")
            && gw_b
                .router()
                .peer_states()
                .iter()
                .any(|p| p.card.id == "admin-d")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        gw_c.mesh_shared()
            .unwrap()
            .pq_config()
            .unwrap()
            .verifier
            .ring_epoch(),
        3,
        "worker-c must auto-sync TrustRing epoch 2 -> 3 over APQT/1 handshake"
    );

    // 5. `admin-d` (the 3rd admin!) revokes FOUNDING `admin-a` (epoch 3 -> 4, CRL rev 1 -> 2)!
    let (rev_ring, rev_crl) = {
        let auth_arc = gw_d.mesh_shared().unwrap().admin_authority().unwrap();
        let mut auth = auth_arc.lock().unwrap();
        let rev = auth.revoke_node("admin-a").unwrap();
        store_d.save_admin_authority(&auth).unwrap();
        (rev.new_ring.unwrap(), rev.crl)
    };
    assert_eq!(rev_ring.payload.epoch, 4);
    let pq_d = gw_d.mesh_shared().unwrap().pq_config().unwrap();
    mesh_http::push_trust_to_peer(&addr_b, &pq_d, None, &[rev_ring]).unwrap();
    mesh_http::push_crl_to_peer(&addr_b, &pq_d, None, &rev_crl).unwrap();

    // 6. Revoked founder `admin-a` trying to reconnect to `admin-b` is REJECTED,
    //    while `admin-b` <-> `admin-d` <-> `worker-c` continue working seamlessly!
    let pool_a = hive_auth::PqClientPool::new();
    let res_a = mesh_http::post_json_with_pq(
        &addr_b,
        "/v1/gossip",
        None,
        Some(&pq_a),
        Some(&pool_a),
        b"{}",
        5_000,
    );
    assert!(
        res_a.is_err(),
        "revoked founder admin-a must be rejected by surviving admins"
    );

    let ping_reply = send_envelope_wait(
        &mut gw_d,
        &mut gw_b,
        &root.join("inbox-d"),
        "peer://admin-b",
        "surviving-admins-alive",
    );
    assert_eq!(ping_reply.headers.exit_code, Some(0));

    drop(gw_b);
    drop(gw_c);
    drop(gw_d);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_blind_relay_nat_admin_enrollment() {
    let root = temp_dir("relay-nat-enroll");
    let id_admin_dir = root.join("id-nat-admin");
    let id_edge_dir = root.join("id-edge-worker");

    let store_admin = IdentityStore::new(&id_admin_dir);
    let _ = store_admin
        .bootstrap_or_load_admin("nat-admin", Some("relay-enroll-cluster"))
        .unwrap();

    // Start blind Relay server (no cluster verifier required for multi-tenant blind relay).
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
            let hub = RelayHub::new_pq(None, format!("http://{addr}"), None);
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

    // NAT-behind admin: NO direct TCP listener (`listen_addr: None`), outbound Relay WS only!
    let mut gw_admin = HiveGateway::open(DaemonConfig {
        node_id: "nat-admin".into(),
        inbox_dir: root.join("inbox-nat-admin"),
        listen_addr: None,
        relay_url: Some(relay_url.clone()),
        direct_reachable: false,
        identity_dir: Some(id_admin_dir.clone()),
        ..Default::default()
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gw_admin.step_once();
        if gw_admin
            .mesh_shared()
            .and_then(|s| s.relay_client())
            .is_some_and(|r| r.is_connected())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        gw_admin
            .mesh_shared()
            .unwrap()
            .relay_client()
            .unwrap()
            .is_connected()
    );

    // Issue ticket with empty `seed_addr` + `relay_url` -> forces Blind-E2E Relay enrollment!
    let ticket = {
        let auth_arc = gw_admin.mesh_shared().unwrap().admin_authority().unwrap();
        let mut auth = auth_arc.lock().unwrap();
        let t = auth
            .issue_ticket(
                "",
                Some(relay_url.clone()),
                NodeRole::Worker,
                vec!["nat-edge".into()],
                600,
                1,
            )
            .unwrap();
        store_admin.save_admin_authority(&auth).unwrap();
        t
    };
    assert_eq!(ticket.payload.issuer_node_id.as_deref(), Some("nat-admin"));

    // New edge worker enrolls purely through the Blind Relay (zero direct path to nat-admin)!
    let store_edge = IdentityStore::new(&id_edge_dir);
    let id_edge = store_edge.load_or_create_node_identity().unwrap();
    let req_edge = cert::build_enroll_request(&ticket, "edge-worker", &id_edge).unwrap();
    let resp_edge = mesh_http::enroll_via_relay(&relay_url, "nat-admin", &req_edge, 10_000)
        .expect("blind-E2E enrollment through Relay must succeed");
    let bundle_edge = cert::open_enroll_response(&resp_edge, &id_edge, &ticket).unwrap();
    assert_eq!(bundle_edge.node_cert.payload.node_id, "edge-worker");
    assert_eq!(bundle_edge.node_cert.payload.role, NodeRole::Worker);
    store_edge.save_enrolled_bundle(&bundle_edge).unwrap();

    // Start `edge-worker` connected to Relay and verify Blind-E2E messaging with `nat-admin`!
    let mut gw_edge = HiveGateway::open(DaemonConfig {
        node_id: "edge-worker".into(),
        inbox_dir: root.join("inbox-edge"),
        listen_addr: None,
        relay_url: Some(relay_url),
        direct_reachable: false,
        identity_dir: Some(id_edge_dir.clone()),
        ..Default::default()
    })
    .unwrap();

    let deadline2 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline2 {
        gw_admin.step_once();
        gw_edge.step_once();
        if gw_admin
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "edge-worker")
            && gw_edge
                .router()
                .peer_states()
                .iter()
                .any(|p| p.card.id == "nat-admin")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    let reply = send_envelope_wait(
        &mut gw_admin,
        &mut gw_edge,
        &root.join("inbox-nat-admin"),
        "peer://edge-worker",
        "hello-nat-enrolled",
    );
    assert_eq!(reply.headers.exit_code, Some(0));

    let _ = stop_tx.send(());
    let _ = relay_thread.join();
    drop(gw_admin);
    drop(gw_edge);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_direct_first_upgrade_from_relay_and_relay_topology_crawl() {
    let root = temp_dir("direct-first-relay-crawl");
    let id_a_dir = root.join("id-lan-a");
    let id_b_dir = root.join("id-lan-b");
    let id_c_dir = root.join("id-nat-c");

    let store_a = IdentityStore::new(&id_a_dir);
    let (mut auth, _, _) = store_a
        .bootstrap_or_load_admin("lan-a", Some("direct-first"))
        .unwrap();
    let enroll = |dir: &PathBuf, node_id: &str, auth: &mut hive_auth::AdminAuthority| {
        let st = IdentityStore::new(dir);
        let id = st.load_or_create_node_identity().unwrap();
        let (cert, _) = auth
            .issue_node_cert(
                node_id,
                NodeRole::Admin,
                vec![],
                id.signing.public_key(),
                id.kem.public_key(),
                3600,
            )
            .unwrap();
        (st, cert)
    };
    let (st_b, cert_b) = enroll(&id_b_dir, "lan-b", &mut auth);
    let (st_c, cert_c) = enroll(&id_c_dir, "nat-c", &mut auth);
    let chain = auth.trust_chain();
    let crl = auth.crl();
    store_a.save_admin_authority(&auth).unwrap();
    for (st, cert) in [(st_b, cert_b), (st_c, cert_c)] {
        st.save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: chain.clone(),
            node_cert: cert,
            crl: crl.clone(),
            policy: None,
        })
        .unwrap();
    }

    // Start Blind-E2E Relay server.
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
            let hub = RelayHub::new_pq(None, format!("http://{addr}"), None);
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

    // `lan-a` and `lan-b`: BOTH have `direct_reachable: false` and ZERO `seeds` (Relay-only config!),
    // yet both listen locally — simulating two Tailscale peers meeting via a public Relay.
    let mut gw_a = HiveGateway::open(DaemonConfig {
        node_id: "lan-a".into(),
        inbox_dir: root.join("inbox-a"),
        listen_addr: Some("127.0.0.1:0".into()),
        relay_url: Some(relay_url.clone()),
        direct_reachable: false,
        identity_dir: Some(id_a_dir),
        ..Default::default()
    })
    .unwrap();
    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "lan-b".into(),
        inbox_dir: root.join("inbox-b"),
        listen_addr: Some("127.0.0.1:0".into()),
        relay_url: Some(relay_url.clone()),
        direct_reachable: false,
        identity_dir: Some(id_b_dir),
        ..Default::default()
    })
    .unwrap();

    // Wait for `lan-a` and `lan-b` to auto-probe and upgrade BOTH directions to Direct `anixh://`!
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        gw_a.step_once();
        gw_b.step_once();
        let a_direct_b = gw_a
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "lan-b" && p.card.endpoint.as_str().starts_with("anixh://"));
        let b_direct_a = gw_b
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "lan-a" && p.card.endpoint.as_str().starts_with("anixh://"));
        if a_direct_b && b_direct_a {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        gw_a.router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "lan-b" && p.card.endpoint.as_str().starts_with("anixh://")),
        "lan-a must auto-upgrade lan-b from anixr:// to direct anixh://"
    );
    assert!(
        gw_b.router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "lan-a" && p.card.endpoint.as_str().starts_with("anixh://")),
        "lan-b must auto-upgrade lan-a from anixr:// to direct anixh://"
    );

    // Now bring up pure-NAT `nat-c` (NO listener!) on Relay — triggers a fresh Relay Directory
    // broadcast. `lan-a` <-> `lan-b` MUST NOT be downgraded back to `anixr://`!
    let mut gw_c = HiveGateway::open(DaemonConfig {
        node_id: "nat-c".into(),
        inbox_dir: root.join("inbox-c"),
        listen_addr: None,
        relay_url: Some(relay_url),
        direct_reachable: false,
        identity_dir: Some(id_c_dir),
        ..Default::default()
    })
    .unwrap();

    let deadline2 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline2 {
        gw_a.step_once();
        gw_b.step_once();
        gw_c.step_once();
        let a_sees_c = gw_a
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "nat-c");
        let c_sees_a = gw_c
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "lan-a");
        if a_sees_c && c_sees_a {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    // Verify `lan-a -> lan-b` stayed Direct `anixh://` even after Relay Directory refresh!
    assert!(
        gw_a.router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "lan-b" && p.card.endpoint.as_str().starts_with("anixh://")),
        "Relay Directory broadcast must NEVER downgrade active direct P2P link to anixr://"
    );

    // Crawl mesh from `lan-a` -> MUST crawl BOTH direct `lan-b` AND pure-NAT `nat-c` via Relay!
    let view = anix_hive::crawl_mesh_from_shared(&gw_a.mesh_shared().unwrap(), None);
    assert_eq!(view.gateways_crawled, 3);
    let edge_ab = view
        .edges
        .iter()
        .find(|e| e.from == "lan-a" && e.to == "lan-b")
        .expect("direct edge lan-a -> lan-b");
    assert_eq!(edge_ab.scheme, "anixh");
    assert!(!edge_ab.is_relay);

    let edge_ca = view
        .edges
        .iter()
        .find(|e| e.from == "nat-c" && e.to == "lan-a")
        .expect("crawled outgoing edge nat-c -> lan-a via Blind-E2E Relay");
    assert!(edge_ca.is_relay || edge_ca.scheme == "anixh");

    let _ = stop_tx.send(());
    let _ = relay_thread.join();
    drop(gw_a);
    drop(gw_b);
    drop(gw_c);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_inbound_nat_gossip_preserves_relay_and_pq_reload_restarts_relay() {
    let root = temp_dir("inbound-nat-reload");
    let id_vps_dir = root.join("id-vps");
    let id_nat_dir = root.join("id-nat");
    let store_vps = IdentityStore::new(&id_vps_dir);
    let (mut auth, _, _) = store_vps
        .bootstrap_or_load_admin("vps-a", Some("hive-nat-test"))
        .unwrap();

    // Start PQ-enforcing Blind-E2E Relay server (blind verifier=None, enforces ML-DSA-65 RegisterAuth).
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
            let hub = RelayHub::new_pq(None, format!("http://{addr}"), None);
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

    // 1. Start public `vps-a` (listening + Relay).
    let mut gw_vps = HiveGateway::open(DaemonConfig {
        node_id: "vps-a".into(),
        inbox_dir: root.join("inbox-vps"),
        listen_addr: Some("127.0.0.1:0".into()),
        relay_url: Some(relay_url.clone()),
        direct_reachable: true,
        identity_dir: Some(id_vps_dir),
        ..Default::default()
    })
    .unwrap();
    let vps_ep = format!("anixh://{}", gw_vps.mesh_shared().unwrap().advertise());

    // 2. Start `nat-b` BEFORE PQ enrollment (empty `id_nat_dir`, same `relay_url`!),
    //    advertising an unreachable port `127.0.0.1:1` (simulating NAT private IP from VPS POV).
    fs::create_dir_all(&id_nat_dir).unwrap();
    let mut gw_nat = HiveGateway::open(DaemonConfig {
        node_id: "nat-b".into(),
        inbox_dir: root.join("inbox-nat"),
        listen_addr: None,
        advertise_addr: Some("127.0.0.1:1".into()),
        seeds: vec![vps_ep.clone()],
        relay_url: Some(relay_url.clone()),
        direct_reachable: false,
        identity_dir: Some(id_nat_dir.clone()),
        ..Default::default()
    })
    .unwrap();
    gw_vps.step_once();
    gw_nat.step_once();

    // 3. Enroll `nat-b` into `id_nat_dir` and trigger hot-reload with IDENTICAL `relay_url` &
    //    `identity_dir` — `apply_network_reload` MUST detect `pq_changed` and restart `relay_client`!
    let store_nat = IdentityStore::new(&id_nat_dir);
    let nat_id = store_nat.load_or_create_node_identity().unwrap();
    let (nat_cert, _) = auth
        .issue_node_cert(
            "nat-b",
            NodeRole::Admin,
            vec![],
            nat_id.signing.public_key(),
            nat_id.kem.public_key(),
            3600,
        )
        .unwrap();
    store_vps.save_admin_authority(&auth).unwrap();
    store_nat
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: auth.trust_chain(),
            node_cert: nat_cert,
            crl: auth.crl(),
            policy: None,
        })
        .unwrap();

    gw_nat
        .mesh_shared()
        .unwrap()
        .reload_network(mesh_http::NetworkReloadConfig {
            listen_addr: None,
            advertise_addr: Some("127.0.0.1:1".into()),
            token: None,
            seeds: vec![vps_ep.clone()],
            relay_url: Some(relay_url.clone()),
            extra_relays: Vec::new(),
            direct_reachable: false,
            identity_dir: Some(id_nat_dir.clone()),
            acl_rules: Vec::new(),
            labels: Default::default(),
            taints: Vec::new(),
        });

    // Wait for `nat-b` to connect to PQ Relay, gossip outbound to `vps-a`, and settle routes.
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        gw_vps.step_once();
        gw_nat.step_once();
        let nat_relay_ok = gw_nat
            .mesh_shared()
            .unwrap()
            .relay_client()
            .is_some_and(|r| r.is_connected());
        let nat_direct_vps = gw_nat
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "vps-a" && p.card.endpoint.as_str() == vps_ep);
        let vps_relay_nat = gw_vps
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "nat-b" && p.card.endpoint.as_str() == "anixr://nat-b");
        if nat_relay_ok && nat_direct_vps && vps_relay_nat {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    assert!(
        gw_nat
            .mesh_shared()
            .unwrap()
            .relay_client()
            .is_some_and(|r| r.is_connected()),
        "hot-reload after PQ enrollment MUST restart relay_client so PQ Relay authenticates"
    );
    assert!(
        gw_nat
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "vps-a" && p.card.endpoint.as_str() == vps_ep),
        "nat-b -> vps-a must stay verified direct anixh://"
    );
    assert!(
        gw_vps
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "nat-b" && p.card.endpoint.as_str() == "anixr://nat-b"),
        "vps-a -> nat-b must keep anixr://nat-b and NOT be overwritten by unverified inbound gossip"
    );

    // 4. Verify live ping `vps-a -> nat-b` succeeds over `anixr://nat-b`!
    let reply = send_envelope_wait(
        &mut gw_vps,
        &mut gw_nat,
        &root.join("inbox-vps"),
        "cap://ping.nat-b",
        "hello-nat",
    );
    assert!(
        reply.body.contains("nat-b"),
        "ping vps-a -> nat-b via Relay must succeed, got: {}",
        reply.body
    );

    let _ = stop_tx.send(());
    let _ = relay_thread.join();
    drop(gw_vps);
    drop(gw_nat);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_multi_relay_pool_failover_and_advertise_discovery() {
    let root = temp_dir("multi-relay-failover");
    let id_a_dir = root.join("id-a");
    let id_b_dir = root.join("id-b");
    let store_a = IdentityStore::new(&id_a_dir);
    let (mut auth, _, _) = store_a
        .bootstrap_or_load_admin("node-a", Some("hive-multi-relay"))
        .unwrap();
    let store_b = IdentityStore::new(&id_b_dir);
    let id_b = store_b.load_or_create_node_identity().unwrap();
    let (cert_b, _) = auth
        .issue_node_cert(
            "node-b",
            NodeRole::Worker,
            Vec::new(),
            id_b.signing.public_key(),
            id_b.kem.public_key(),
            3600,
        )
        .unwrap();
    store_a.save_admin_authority(&auth).unwrap();
    store_b
        .save_enrolled_bundle(&hive_auth::cert::EnrolledBundle {
            trust_chain: auth.trust_chain(),
            node_cert: cert_b,
            crl: auth.crl(),
            policy: None,
        })
        .unwrap();

    let spawn_relay = |adv_override: Option<String>| {
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let adv = adv_override.unwrap_or_else(|| format!("http://{addr}"));
                let hub = RelayHub::new_pq(None, adv, None);
                let app = build_relay_router(hub);
                let _ = addr_tx.send(addr);
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = stop_rx.await;
                    })
                    .await;
            });
        });
        let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (format!("http://{addr}"), stop_tx, handle)
    };

    let (relay1_url, stop_tx1, relay_thread1) =
        spawn_relay(Some("http://relay1.anix.test:39777".into()));
    let (relay2_url, stop_tx2, relay_thread2) = spawn_relay(None);

    let mut gw_a = HiveGateway::open(DaemonConfig {
        node_id: "node-a".into(),
        inbox_dir: root.join("inbox-a"),
        listen_addr: None,
        relay_url: Some(relay1_url.clone()),
        extra_relays: vec![relay2_url.clone()],
        direct_reachable: false,
        identity_dir: Some(id_a_dir),
        ..Default::default()
    })
    .unwrap();
    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "node-b".into(),
        inbox_dir: root.join("inbox-b"),
        listen_addr: None,
        relay_url: Some(relay1_url.clone()),
        extra_relays: vec![relay2_url.clone()],
        direct_reachable: false,
        identity_dir: Some(id_b_dir),
        ..Default::default()
    })
    .unwrap();

    // Wait until node-a connects to BOTH relays with measured RTTs and sees node-b.
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        gw_a.step_once();
        gw_b.step_once();
        let rc_a = gw_a.mesh_shared().and_then(|m| m.relay_client());
        let both_connected = rc_a.as_ref().is_some_and(|rc| {
            let st = rc.relay_statuses();
            st.len() == 2 && st.iter().all(|s| s.connected && s.rtt_ms.is_some())
        });
        let sees_b = gw_a
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-b");
        let sees_a = gw_b
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-a");
        if both_connected && sees_b && sees_a {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let rc_a = gw_a.mesh_shared().unwrap().relay_client().unwrap();
    let statuses = rc_a.relay_statuses();
    assert_eq!(statuses.len(), 2, "expected 2 relays in pool: {statuses:?}");
    assert!(
        statuses.iter().all(|s| s.connected && s.rtt_ms.is_some()),
        "both relays should be connected with measured RTT: {statuses:?}"
    );
    assert!(
        rc_a.public_relay_urls()
            .iter()
            .any(|u| u == "http://relay1.anix.test:39777"),
        "Challenge.advertise_url must surface in public_relay_urls: {:?}",
        rc_a.public_relay_urls()
    );

    // 1. Ping succeeds with both relays active.
    let r1 = send_envelope_wait(
        &mut gw_a,
        &mut gw_b,
        &root.join("inbox-a"),
        "cap://ping.node-b",
        "before-failover",
    );
    assert!(
        r1.body.contains("node-b"),
        "initial ping failed: {}",
        r1.body
    );

    // 2. Kill relay1 completely — traffic MUST automatically fail over to relay2!
    let _ = stop_tx1.send(());
    let _ = relay_thread1.join();

    // Wait briefly until relay1 slot detects disconnect while relay2 stays connected.
    let drop_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < drop_deadline {
        gw_a.step_once();
        gw_b.step_once();
        let st = rc_a.relay_statuses();
        let r1_down = st.iter().any(|s| s.url == relay1_url && !s.connected);
        let r2_up = st.iter().any(|s| s.url == relay2_url && s.connected);
        if r1_down && r2_up {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let r2 = send_envelope_wait(
        &mut gw_a,
        &mut gw_b,
        &root.join("inbox-a"),
        "cap://ping.node-b",
        "after-failover",
    );
    assert!(
        r2.body.contains("node-b"),
        "ping after relay1 shutdown MUST fail over to relay2 automatically, got: {}",
        r2.body
    );

    let _ = stop_tx2.send(());
    let _ = relay_thread2.join();
    drop(gw_a);
    drop(gw_b);
    let _ = fs::remove_dir_all(&root);
}
