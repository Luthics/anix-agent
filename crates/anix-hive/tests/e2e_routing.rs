use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anix_hive::{
    AgentSpawner, DaemonConfig, Endpoint, HiveGateway, MaildirEnvelope, MaildirHeaders, PeerCard,
    SpawnerConfig, maildir, relay::RelayPeerInfoExt,
};
use hive_auth::{IdentityStore, NodeRole, cert::EnrolledBundle};
use uuid::Uuid;

/// Provision a test Leaderless Multi-Admin PQ cluster (`ML-DSA-65` + `ML-KEM-768`) and return
/// per-node `identity_dir` paths enrolled in the same cluster.
fn provision_pq_identities(root: &Path, nodes: &[(&str, NodeRole)]) -> Vec<PathBuf> {
    let founder_dir = root.join("id-founder");
    let founder_store = IdentityStore::new(&founder_dir);
    let (mut auth, _, _) = founder_store
        .bootstrap_or_load_admin("test-founder", Some("test-cluster"))
        .unwrap();
    let mut dirs = Vec::with_capacity(nodes.len());
    let mut issued = Vec::with_capacity(nodes.len());
    for (node_id, role) in nodes {
        let dir = root.join(format!("id-{node_id}"));
        let store = IdentityStore::new(&dir);
        let id = store.load_or_create_node_identity().unwrap();
        let (node_cert, _) = auth
            .issue_node_cert(
                *node_id,
                *role,
                Vec::new(),
                id.signing.public_key(),
                id.kem.public_key(),
                365 * 24 * 3600,
            )
            .unwrap();
        issued.push((dir.clone(), node_cert));
        dirs.push(dir);
    }
    let final_chain = auth.trust_chain();
    let final_crl = auth.crl();
    for (dir, node_cert) in issued {
        let store = IdentityStore::new(&dir);
        store
            .save_enrolled_bundle(&EnrolledBundle {
                trust_chain: final_chain.clone(),
                node_cert,
                crl: final_crl.clone(),
                policy: None,
            })
            .unwrap();
    }
    dirs
}

fn temp_workspace(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "anix-hive-test-{label}-{}",
        Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn send_routed(
    gateway: &Path,
    reply_dir: &Path,
    msg_id: &str,
    to: &str,
    hop_limit: &str,
    body: &str,
) {
    let mut headers = MaildirHeaders {
        message_id: Some(msg_id.into()),
        reply_to: Some(reply_dir.display().to_string()),
        from: Some("caller".into()),
        ..Default::default()
    };
    headers.extra.insert("to".into(), to.into());
    headers.extra.insert("hop-limit".into(), hop_limit.into());
    maildir::deliver_maildir(
        gateway,
        &MaildirEnvelope {
            headers,
            body: body.into(),
        },
    )
    .unwrap();
}

#[test]
fn windows_drive_paths_are_parsed_as_local_maildir() {
    let bare = Endpoint::from(r"C:\Users\wenl\.local\run\anix\worker.inbox");
    assert_eq!(bare.scheme(), None);
    assert_eq!(bare.target(), r"C:\Users\wenl\.local\run\anix\worker.inbox");

    let uri = Endpoint::from("maildir://C:/Users/wenl/worker.inbox");
    assert_eq!(uri.scheme(), Some("maildir"));
    assert_eq!(uri.target(), "C:/Users/wenl/worker.inbox");
}

#[test]
fn e2e_maildir_failover_and_pheromone_learning() {
    let root = temp_workspace("failover");
    let gw_inbox = root.join("gw");
    let peer_a_inbox = root.join("peer-a");
    let peer_b_inbox = root.join("peer-b");
    let caller_reply = root.join("caller-reply");
    maildir::ensure_maildir(&peer_a_inbox).unwrap();
    maildir::ensure_maildir(&peer_b_inbox).unwrap();
    maildir::ensure_maildir(&caller_reply).unwrap();

    let mut gw = HiveGateway::open(DaemonConfig {
        node_id: "gw-local".into(),
        inbox_dir: gw_inbox.clone(),
        max_attempts: 3,
        ..Default::default()
    })
    .unwrap();

    gw.router_mut().register_peer(PeerCard {
        id: "peer-a".into(),
        endpoint: Endpoint::from(format!("maildir://{}", peer_a_inbox.display())),
        capabilities: vec!["rust.audit".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 4,
        timeout_ms: 10_000,
        enabled: true,
    });
    gw.router_mut().register_peer(PeerCard {
        id: "peer-b".into(),
        endpoint: Endpoint::from(format!("maildir://{}", peer_b_inbox.display())),
        capabilities: vec!["rust.audit".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 2,
        max_concurrency: 4,
        timeout_ms: 10_000,
        enabled: true,
    });

    send_routed(
        &gw_inbox,
        &caller_reply,
        "req-1",
        "cap://rust.audit",
        "4",
        "check lock order",
    );
    assert_eq!(gw.step_once(), 1);

    let a_msgs = maildir::claim_new(&peer_a_inbox).unwrap();
    assert_eq!(a_msgs.len(), 1);
    let hop1 = &a_msgs[0].envelope;
    maildir::deliver_reply(
        Path::new(hop1.headers.reply_to.as_deref().unwrap()),
        hop1.message_id(),
        "peer-a",
        1,
        "peer-a overloaded",
    )
    .unwrap();

    assert_eq!(gw.step_once(), 1);

    let b_msgs = maildir::claim_new(&peer_b_inbox).unwrap();
    assert_eq!(b_msgs.len(), 1);
    let hop2 = &b_msgs[0].envelope;
    assert_eq!(
        hop2.headers.extra.get("attempt").map(String::as_str),
        Some("1")
    );
    maildir::deliver_reply(
        Path::new(hop2.headers.reply_to.as_deref().unwrap()),
        hop2.message_id(),
        "peer-b",
        0,
        "no deadlock found",
    )
    .unwrap();

    assert_eq!(gw.step_once(), 1);
    let replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].envelope.headers.in_reply_to.as_deref(),
        Some("req-1")
    );
    assert_eq!(replies[0].envelope.headers.from.as_deref(), Some("peer-b"));
    assert_eq!(replies[0].envelope.headers.exit_code, Some(0));
    assert_eq!(replies[0].envelope.body, "no deadlock found");

    send_routed(
        &gw_inbox,
        &caller_reply,
        "req-2",
        "cap://rust.audit",
        "4",
        "second check",
    );
    assert_eq!(gw.step_once(), 1);
    assert!(maildir::claim_new(&peer_a_inbox).unwrap().is_empty());
    let b_msgs2 = maildir::claim_new(&peer_b_inbox).unwrap();
    assert_eq!(b_msgs2.len(), 1);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_two_hop_mesh_relay() {
    let root = temp_workspace("two-hop");
    let gw_a_inbox = root.join("gw-a");
    let gw_b_inbox = root.join("gw-b");
    let worker_inbox = root.join("worker-gpu");
    let caller_reply = root.join("caller-reply");
    maildir::ensure_maildir(&worker_inbox).unwrap();
    maildir::ensure_maildir(&caller_reply).unwrap();

    let mut gw_a = HiveGateway::open(DaemonConfig {
        node_id: "gw-a".into(),
        inbox_dir: gw_a_inbox.clone(),
        ..Default::default()
    })
    .unwrap();
    gw_a.router_mut().register_peer(PeerCard {
        id: "gw-b".into(),
        endpoint: Endpoint::from(format!("maildir://{}", gw_b_inbox.display())),
        capabilities: vec![],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: true,
        cost_tier: 1,
        max_concurrency: 8,
        timeout_ms: 10_000,
        enabled: true,
    });

    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "gw-b".into(),
        inbox_dir: gw_b_inbox.clone(),
        ..Default::default()
    })
    .unwrap();
    gw_b.router_mut().register_peer(PeerCard {
        id: "worker-gpu".into(),
        endpoint: Endpoint::from(format!("maildir://{}", worker_inbox.display())),
        capabilities: vec!["gpu.infer".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 2,
        timeout_ms: 10_000,
        enabled: true,
    });

    send_routed(
        &gw_a_inbox,
        &caller_reply,
        "m-2hop",
        "cap://gpu.infer",
        "4",
        "run bench",
    );
    assert_eq!(gw_a.step_once(), 1);
    assert_eq!(gw_b.step_once(), 1);

    let w_msgs = maildir::claim_new(&worker_inbox).unwrap();
    assert_eq!(w_msgs.len(), 1);
    let w_env = &w_msgs[0].envelope;
    assert_eq!(
        w_env.headers.extra.get("route-path").map(String::as_str),
        Some("gw-a,gw-b")
    );
    assert_eq!(
        w_env.headers.extra.get("hop-limit").map(String::as_str),
        Some("2")
    );

    maildir::deliver_reply(
        Path::new(w_env.headers.reply_to.as_deref().unwrap()),
        w_env.message_id(),
        "worker-gpu",
        0,
        "42 tok/s",
    )
    .unwrap();

    assert_eq!(gw_b.step_once(), 1);
    assert_eq!(gw_a.step_once(), 1);

    let final_replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(final_replies.len(), 1);
    assert_eq!(
        final_replies[0].envelope.headers.in_reply_to.as_deref(),
        Some("m-2hop")
    );
    assert_eq!(final_replies[0].envelope.body, "42 tok/s");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_cross_machine_http_mesh_gossip_ping_and_join_md() {
    let root = temp_workspace("http-mesh");
    let mac_inbox = root.join("mac-gw");
    let pc_inbox = root.join("pc-gw");
    let mac_caller_reply = root.join("mac-caller-reply");
    let pc_caller_reply = root.join("pc-caller-reply");
    maildir::ensure_maildir(&mac_caller_reply).unwrap();
    maildir::ensure_maildir(&pc_caller_reply).unwrap();

    let id_dirs = provision_pq_identities(
        &root,
        &[("mac-host", NodeRole::Admin), ("win-pc", NodeRole::Admin)],
    );

    // Start Mac seed gateway on an ephemeral local port.
    let mut mac_gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-host".into(),
        inbox_dir: mac_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_dirs[0].clone()),
        ..Default::default()
    })
    .unwrap();
    let mac_addr = mac_gw.mesh_local_addr().unwrap();

    // Verify GET /join.md works without auth and includes repo URL and node ID.
    let mut stream = TcpStream::connect(mac_addr).unwrap();
    stream
        .write_all(b"GET /join.md HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut join_resp = String::new();
    stream.read_to_string(&mut join_resp).unwrap();
    assert!(join_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(join_resp.contains("https://git.i.yii.asia/luthics/anix-hive"));
    assert!(join_resp.contains("mac-host"));

    // Plaintext HTTP POST /v1/gossip MUST be rejected with 426 Upgrade Required (strict PQ-only).
    {
        let body = r#"{"node_id":"plain-probe","advertise":"127.0.0.1:19999","capabilities":[],"os":"test","arch":"x86_64"}"#;
        let head = format!(
            "POST /v1/gossip HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut s = TcpStream::connect(mac_addr).unwrap();
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 426"),
            "plaintext /v1/gossip must be rejected with 426, got: {resp}"
        );
    }

    // Start Windows-style PC gateway pointing --seed at Mac gateway over APQT/1.
    let mut pc_gw = HiveGateway::open(DaemonConfig {
        node_id: "win-pc".into(),
        inbox_dir: pc_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_dirs[1].clone()),
        seeds: vec![format!("anixh://{mac_addr}")],
        ..Default::default()
    })
    .unwrap();

    // PC gossips with Mac -> both sides automatically discover each other!
    pc_gw.step_once();
    thread::sleep(Duration::from_millis(40));
    mac_gw.step_once();

    // 1. Mac -> PC ping over HTTP Mesh + remote /v1/reply back to Mac caller.
    send_routed(
        &mac_inbox,
        &mac_caller_reply,
        "mac-to-pc-1",
        "peer://win-pc",
        "4",
        "hello pc",
    );
    mac_gw.step_once();
    thread::sleep(Duration::from_millis(40));
    pc_gw.step_once();
    thread::sleep(Duration::from_millis(40));
    mac_gw.step_once();

    let mac_replies = maildir::claim_new(&mac_caller_reply).unwrap();
    assert_eq!(mac_replies.len(), 1);
    assert_eq!(
        mac_replies[0].envelope.headers.in_reply_to.as_deref(),
        Some("mac-to-pc-1")
    );
    assert_eq!(mac_replies[0].envelope.headers.exit_code, Some(0));
    assert!(mac_replies[0].envelope.body.contains("pong from win-pc"));
    assert!(mac_replies[0].envelope.body.contains("hello pc"));

    // 2. PC -> Mac ping in reverse direction!
    send_routed(
        &pc_inbox,
        &pc_caller_reply,
        "pc-to-mac-1",
        "peer://mac-host",
        "4",
        "hello mac",
    );
    pc_gw.step_once();
    thread::sleep(Duration::from_millis(40));
    mac_gw.step_once();
    thread::sleep(Duration::from_millis(40));
    pc_gw.step_once();

    let pc_replies = maildir::claim_new(&pc_caller_reply).unwrap();
    assert_eq!(pc_replies.len(), 1);
    assert_eq!(
        pc_replies[0].envelope.headers.in_reply_to.as_deref(),
        Some("pc-to-mac-1")
    );
    assert_eq!(pc_replies[0].envelope.headers.exit_code, Some(0));
    assert!(pc_replies[0].envelope.body.contains("pong from mac-host"));
    assert!(pc_replies[0].envelope.body.contains("hello mac"));

    // 3. Verify GET /v1/topology over APQT/1 exposes peers, pheromones, and recent routing events.
    let pc_pq = pc_gw
        .mesh_shared()
        .unwrap()
        .pq_config()
        .expect("win-pc PQ config");
    let (topo_status, topo_body) = pc_gw
        .mesh_shared()
        .unwrap()
        .pq_pool()
        .request_json(
            &mac_addr.to_string(),
            "GET",
            "/v1/topology",
            b"",
            &pc_pq,
            Duration::from_secs(5),
        )
        .unwrap();
    let topo_resp = String::from_utf8_lossy(&topo_body);
    assert_eq!(topo_status, 200, "got: {topo_resp}");
    assert!(topo_resp.contains("\"node_id\":\"mac-host\""));
    assert!(topo_resp.contains("\"id\":\"win-pc\""));
    assert!(topo_resp.contains("\"recent_events\":["));

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn e2e_external_transport_plugin() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_workspace("plugin");
    let gw_inbox = root.join("gw");
    let plugins_dir = root.join("plugins");
    let caller_reply = root.join("caller-reply");
    fs::create_dir_all(&plugins_dir).unwrap();
    maildir::ensure_maildir(&caller_reply).unwrap();

    let plugin_path = plugins_dir.join("anix-hive-transport-mock");
    fs::write(
        &plugin_path,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"ok\":true,\"reply\":{\"exit_code\":0,\"body\":\"hello from mock plugin\"}}'\n",
    )
    .unwrap();
    fs::set_permissions(&plugin_path, fs::Permissions::from_mode(0o755)).unwrap();

    let mut gw = HiveGateway::open(DaemonConfig {
        node_id: "gw-plugin".into(),
        inbox_dir: gw_inbox.clone(),
        plugins_dir: Some(plugins_dir),
        ..Default::default()
    })
    .unwrap();
    gw.router_mut().register_peer(PeerCard {
        id: "remote-http-node".into(),
        endpoint: Endpoint::from("mock://100.64.0.1:18923/messages"),
        capabilities: vec!["anix.core".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 2,
        timeout_ms: 5_000,
        enabled: true,
    });

    send_routed(
        &gw_inbox,
        &caller_reply,
        "m-plug",
        "cap://anix.core",
        "3",
        "ping plugin",
    );
    assert_eq!(gw.step_once(), 1);

    let replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].envelope.headers.in_reply_to.as_deref(),
        Some("m-plug")
    );
    assert_eq!(replies[0].envelope.headers.exit_code, Some(0));
    assert_eq!(replies[0].envelope.body, "hello from mock plugin");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_spawner_create_route_and_stop() {
    let root = temp_workspace("spawner");
    let gw_inbox = root.join("gw");
    let peers_dir = root.join("peers");
    let spawner_state = root.join("spawner-state");
    let caller_reply = root.join("caller-reply");
    maildir::ensure_maildir(&caller_reply).unwrap();

    let mut spawner = AgentSpawner::open(SpawnerConfig {
        node_id: "mac-test".into(),
        state_dir: spawner_state,
        peers_dir: peers_dir.clone(),
        max_agents: 4,
        ..Default::default()
    })
    .unwrap();

    let mut gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-test".into(),
        inbox_dir: gw_inbox.clone(),
        peers_dir: Some(peers_dir.clone()),
        reload_interval_ms: 10,
        ..Default::default()
    })
    .unwrap();

    send_routed(
        &gw_inbox,
        &caller_reply,
        "req-spawn",
        "cap://spawn.mac-test",
        "4",
        r#"{"op":"spawn","id":"demo-echo","backend":"echo","capabilities":["demo.echo"]}"#,
    );
    assert_eq!(gw.step_once(), 1);
    assert_eq!(spawner.step_once(), 1);
    assert_eq!(gw.step_once(), 1);

    let spawn_replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(spawn_replies.len(), 1);
    assert_eq!(spawn_replies[0].envelope.headers.exit_code, Some(0));
    assert!(spawn_replies[0].envelope.body.contains("\"demo-echo\""));

    thread::sleep(Duration::from_millis(20));
    gw.step_once();

    send_routed(
        &gw_inbox,
        &caller_reply,
        "req-echo",
        "cap://demo.echo",
        "4",
        "hello newly spawned agent",
    );
    assert_eq!(gw.step_once(), 1);
    assert_eq!(spawner.step_once(), 1);
    assert_eq!(gw.step_once(), 1);

    let echo_replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(echo_replies.len(), 1);
    assert_eq!(echo_replies[0].envelope.headers.exit_code, Some(0));
    assert!(
        echo_replies[0]
            .envelope
            .body
            .contains("echo: hello newly spawned agent")
    );

    send_routed(
        &gw_inbox,
        &caller_reply,
        "req-stop",
        "cap://spawn.mac-test",
        "4",
        r#"{"op":"stop","id":"demo-echo"}"#,
    );
    assert_eq!(gw.step_once(), 1);
    assert_eq!(spawner.step_once(), 1);
    assert_eq!(gw.step_once(), 1);

    let stop_replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(stop_replies.len(), 1);
    assert_eq!(stop_replies[0].envelope.headers.exit_code, Some(0));
    assert!(!peers_dir.join("demo-echo.toml").exists());

    drop(spawner);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_relay_derp_cross_nat_routing_and_reply() {
    let root = temp_workspace("relay-derp");
    let gw_a_inbox = root.join("gw-a");
    let gw_b_inbox = root.join("gw-b");
    let worker_b_inbox = root.join("worker-b");
    let caller_reply = root.join("caller-reply");
    maildir::ensure_maildir(&worker_b_inbox).unwrap();
    maildir::ensure_maildir(&caller_reply).unwrap();

    // 1. Start a real Axum Relay / DERP Hub on an ephemeral loopback port.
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
            let _ = addr_tx.send(addr);
            let hub =
                anix_hive::RelayHub::new(Some("relay-secret".into()), format!("http://{addr}"));
            let app = anix_hive::build_relay_router(hub);
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });
    });
    let relay_addr = addr_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let relay_url = format!("http://{relay_addr}");

    // 2. Start TWO one-way NAT HiveGateways with enrolled PQ identities (ML-DSA-65 + ML-KEM-768).
    //    Neither opens a TCP port; both connect outbound WS with RegisterAuth & blind E2E envelopes.
    let id_dirs = provision_pq_identities(
        &root,
        &[("mac-nat", NodeRole::Admin), ("linux-nat", NodeRole::Admin)],
    );
    let mut gw_a = HiveGateway::open(DaemonConfig {
        node_id: "mac-nat".into(),
        inbox_dir: gw_a_inbox.clone(),
        token: Some("relay-secret".into()),
        identity_dir: Some(id_dirs[0].clone()),
        relay_url: Some(relay_url.clone()),
        direct_reachable: false,
        ..Default::default()
    })
    .unwrap();

    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "linux-nat".into(),
        inbox_dir: gw_b_inbox.clone(),
        token: Some("relay-secret".into()),
        identity_dir: Some(id_dirs[1].clone()),
        relay_url: Some(relay_url),
        direct_reachable: false,
        ..Default::default()
    })
    .unwrap();

    // 3. Dynamically register a local capability on Node B (NO config file touched!).
    let mut b_labels = std::collections::BTreeMap::new();
    b_labels.insert("os".into(), "linux".into());
    gw_b.mesh_shared().unwrap().register_local_peer(PeerCard {
        id: "worker-b".into(),
        endpoint: Endpoint::from(format!("maildir://{}", worker_b_inbox.display())),
        capabilities: vec!["nat.echo".into()],
        labels: b_labels,
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 0,
        max_concurrency: 4,
        timeout_ms: 10_000,
        enabled: true,
    });

    // Wait for Relay Directory to advertise `linux-nat` (with `nat.echo`) to Node A.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut discovered = false;
    while Instant::now() < deadline {
        gw_a.step_once();
        gw_b.step_once();
        if gw_a.router().peer_states().iter().any(|p| {
            p.card.id == "linux-nat"
                && p.card.endpoint.as_str() == "anixr://linux-nat"
                && p.card.capabilities.iter().any(|c| c == "nat.echo")
        }) {
            discovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        discovered,
        "Node A did not discover one-way NAT Node B via Relay Directory"
    );

    // 4. Node A routes `cap://nat.echo` -> Relay WS -> Node B -> worker-b -> reply back through Relay WS!
    send_routed(
        &gw_a_inbox,
        &caller_reply,
        "req-nat-1",
        "cap://nat.echo",
        "4",
        "hello across NAT via DERP",
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_reply = None;
    while Instant::now() < deadline {
        gw_a.step_once();
        gw_b.step_once();
        if let Ok(msgs) = maildir::claim_new(&worker_b_inbox) {
            for m in msgs {
                let rt = m.envelope.headers.reply_to.clone().unwrap();
                maildir::deliver_reply(
                    Path::new(&rt),
                    m.envelope.message_id(),
                    "worker-b",
                    0,
                    &format!("derp-ok: {}", m.envelope.body),
                )
                .unwrap();
                maildir::archive_done(&worker_b_inbox, &m.filename);
            }
        }
        if let Ok(replies) = maildir::claim_new(&caller_reply)
            && !replies.is_empty()
        {
            got_reply = Some(replies[0].envelope.clone());
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let reply = got_reply.expect("caller on Node A did not receive reply tunneled back via Relay");
    assert_eq!(reply.headers.exit_code, Some(0));
    assert_eq!(reply.body, "derp-ok: hello across NAT via DERP");

    let _ = stop_tx.send(());
    let _ = relay_thread.join();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_three_node_p2p_transitive_gossip_forms_full_mesh() {
    let root = temp_workspace("p2p-transitive-3node");
    let id_dirs = provision_pq_identities(
        &root,
        &[
            ("node-b", NodeRole::Admin),
            ("node-a", NodeRole::Admin),
            ("node-c", NodeRole::Admin),
        ],
    );
    let mut gw_b = HiveGateway::open(DaemonConfig {
        node_id: "node-b".into(),
        inbox_dir: root.join("gw-b"),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_dirs[0].clone()),
        ..Default::default()
    })
    .unwrap();
    let b_addr = gw_b.mesh_local_addr().unwrap();
    let b_seed = format!("anixh://{b_addr}");

    // Node A only knows Node B.
    let mut gw_a = HiveGateway::open(DaemonConfig {
        node_id: "node-a".into(),
        inbox_dir: root.join("gw-a"),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_dirs[1].clone()),
        seeds: vec![b_seed.clone()],
        ..Default::default()
    })
    .unwrap();

    // Node C also only knows Node B (never told about Node A!).
    let mut gw_c = HiveGateway::open(DaemonConfig {
        node_id: "node-c".into(),
        inbox_dir: root.join("gw-c"),
        listen_addr: Some("127.0.0.1:0".into()),
        identity_dir: Some(id_dirs[2].clone()),
        seeds: vec![b_seed],
        ..Default::default()
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut full_mesh = false;
    while Instant::now() < deadline {
        gw_a.step_once();
        gw_b.step_once();
        gw_c.step_once();

        let a_has_c = gw_a
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-c");
        let c_has_a = gw_c
            .router()
            .peer_states()
            .iter()
            .any(|p| p.card.id == "node-a");
        if a_has_c && c_has_a {
            full_mesh = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        full_mesh,
        "A and C should discover each other transitively via B's known_peers (zero VPS)"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_idempotency_progress_cancel_and_dlq() {
    let root = temp_workspace("idem-prog-dlq");
    let gw_inbox = root.join("gw");
    let worker_inbox = root.join("worker");
    let caller_reply = root.join("caller-reply");
    maildir::ensure_maildir(&worker_inbox).unwrap();
    maildir::ensure_maildir(&caller_reply).unwrap();

    let mut gw = HiveGateway::open(DaemonConfig {
        node_id: "gw-test".into(),
        inbox_dir: gw_inbox.clone(),
        default_timeout_ms: 5_000,
        ..Default::default()
    })
    .unwrap();

    gw.mesh_shared().unwrap().register_local_peer(PeerCard {
        id: "worker-1".into(),
        endpoint: Endpoint::from(format!("maildir://{}", worker_inbox.display())),
        capabilities: vec!["task.run".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 4,
        timeout_ms: 5_000,
        enabled: true,
    });
    gw.step_once();

    // 1. Send request with idempotency key; worker emits a progress frame then final reply.
    let mut hdrs = MaildirHeaders {
        message_id: Some("req-idem-1".into()),
        reply_to: Some(caller_reply.display().to_string()),
        from: Some("tester".into()),
        ..Default::default()
    };
    hdrs.extra.insert("to".into(), "cap://task.run".into());
    hdrs.extra.insert("hop-limit".into(), "4".into());
    hdrs.extra
        .insert("idempotency-key".into(), "order-42".into());
    maildir::deliver_maildir(
        &gw_inbox,
        &MaildirEnvelope {
            headers: hdrs,
            body: "run once".into(),
        },
    )
    .unwrap();
    gw.step_once();

    let w_msgs = maildir::claim_new(&worker_inbox).unwrap();
    assert_eq!(w_msgs.len(), 1);
    let hop_id = w_msgs[0].envelope.message_id().to_string();
    let hop_rt = w_msgs[0].envelope.headers.reply_to.clone().unwrap();

    // Emit progress update first.
    let mut prog_hdrs = MaildirHeaders {
        message_id: Some("prog-1".into()),
        in_reply_to: Some(hop_id.clone()),
        from: Some("worker-1".into()),
        ..Default::default()
    };
    prog_hdrs.extra.insert("msg-kind".into(), "progress".into());
    maildir::deliver_maildir(
        Path::new(&hop_rt),
        &MaildirEnvelope {
            headers: prog_hdrs,
            body: "50% complete".into(),
        },
    )
    .unwrap();
    gw.step_once();

    let caller_prog = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(caller_prog.len(), 1);
    assert_eq!(
        caller_prog[0]
            .envelope
            .headers
            .extra
            .get("msg-kind")
            .map(String::as_str),
        Some("progress")
    );
    assert_eq!(caller_prog[0].envelope.body, "50% complete");

    // Emit final reply.
    maildir::deliver_reply(Path::new(&hop_rt), &hop_id, "worker-1", 0, "done-once").unwrap();
    gw.step_once();
    let caller_done = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(caller_done.len(), 1);
    assert_eq!(caller_done[0].envelope.body, "done-once");

    // 2. Duplicate request with SAME idempotency key returns cached result WITHOUT hitting worker!
    let mut dup_hdrs = MaildirHeaders {
        message_id: Some("req-idem-2".into()),
        reply_to: Some(caller_reply.display().to_string()),
        from: Some("tester".into()),
        ..Default::default()
    };
    dup_hdrs.extra.insert("to".into(), "cap://task.run".into());
    dup_hdrs.extra.insert("hop-limit".into(), "4".into());
    dup_hdrs
        .extra
        .insert("idempotency-key".into(), "order-42".into());
    maildir::deliver_maildir(
        &gw_inbox,
        &MaildirEnvelope {
            headers: dup_hdrs,
            body: "run once".into(),
        },
    )
    .unwrap();
    gw.step_once();

    assert!(
        maildir::claim_new(&worker_inbox).unwrap().is_empty(),
        "duplicate idempotency key must not re-dispatch to worker"
    );
    let cached = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].envelope.body, "done-once");

    // 3. Unroutable request is archived into Dead-Letter Queue (DLQ).
    send_routed(
        &gw_inbox,
        &caller_reply,
        "req-bad",
        "cap://does.not.exist",
        "4",
        "should dlq",
    );
    gw.step_once();
    let dlq_msgs = maildir::claim_new(gw.dlq_dir()).unwrap();
    assert_eq!(dlq_msgs.len(), 1);
    assert!(
        dlq_msgs[0]
            .envelope
            .headers
            .extra
            .contains_key("dlq-reason")
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_discovered_peers_default_not_relay_and_pinned_exec_no_detour() {
    let ann = anix_hive::mesh_http::PeerAnnouncement {
        node_id: "win-node".into(),
        advertise: "100.64.0.4:19001".into(),
        revision: 1,
        capabilities: vec![],
        labels: Default::default(),
        taints: Vec::new(),
        os: "windows".into(),
        arch: "x86_64".into(),
        known_peers: Vec::new(),
        relay_url: None,
        known_relays: Vec::new(),
    };
    let direct_card = ann.into_peer_card();
    assert!(
        !direct_card.is_relay,
        "ordinary direct mesh peers must not default to transit relays"
    );

    let relay_info = anix_hive::relay::RelayPeerInfo {
        node_id: "nat-node".into(),
        advertise_addr: None,
        direct_reachable: false,
        capabilities: vec![],
        labels: Default::default(),
        taints: Vec::new(),
        os: "linux".into(),
        arch: "x86_64".into(),
        last_seen_sec: 1,
        session_epoch: 1,
        cert: None,
    };
    let relay_card = relay_info.to_relay_card();
    assert!(
        !relay_card.is_relay,
        "relay-discovered peers must not default to transit relays"
    );

    let root = temp_workspace("pinned-exec-no-detour");
    let gw_inbox = root.join("gw");
    let target_inbox = root.join("win-node");
    let other_inbox = root.join("vm-relay");
    let caller_reply = root.join("caller-reply");
    maildir::ensure_maildir(&target_inbox).unwrap();
    maildir::ensure_maildir(&other_inbox).unwrap();
    maildir::ensure_maildir(&caller_reply).unwrap();

    let mut gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-local".into(),
        inbox_dir: gw_inbox.clone(),
        max_attempts: 3,
        ..Default::default()
    })
    .unwrap();

    gw.router_mut().register_peer(PeerCard {
        id: "win-node".into(),
        endpoint: Endpoint::from(format!("maildir://{}", target_inbox.display())),
        capabilities: vec!["ping.win-node".into(), "exec.win-node".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: false,
        cost_tier: 1,
        max_concurrency: 4,
        timeout_ms: 10_000,
        enabled: true,
    });
    gw.router_mut().register_peer(PeerCard {
        id: "vm-relay".into(),
        endpoint: Endpoint::from(format!("maildir://{}", other_inbox.display())),
        capabilities: vec!["ping.vm-relay".into()],
        labels: Default::default(),
        taints: Vec::new(),
        is_relay: true,
        cost_tier: 1,
        max_concurrency: 4,
        timeout_ms: 10_000,
        enabled: true,
    });

    send_routed(
        &gw_inbox,
        &caller_reply,
        "exec-fail-1",
        "cap://exec.win-node",
        "4",
        r#"{"cmd":"where nope"}"#,
    );
    assert_eq!(gw.step_once(), 1);

    let target_msgs = maildir::claim_new(&target_inbox).unwrap();
    assert_eq!(target_msgs.len(), 1);
    let hop = &target_msgs[0].envelope;
    maildir::deliver_reply(
        Path::new(hop.headers.reply_to.as_deref().unwrap()),
        hop.message_id(),
        "win-node",
        1,
        r#"{"ok":false,"exit_code":1}"#,
    )
    .unwrap();

    assert_eq!(gw.step_once(), 1);
    assert!(
        maildir::claim_new(&other_inbox).unwrap().is_empty(),
        "non-zero exit from cap://exec.<node> must never detour to vm-relay"
    );
    let replies = maildir::claim_new(&caller_reply).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].envelope.headers.exit_code, Some(1));
    assert!(
        maildir::claim_new(gw.dlq_dir()).unwrap().is_empty(),
        "application exit_code=1 from pinned exec must not pollute DLQ"
    );

    let _ = fs::remove_dir_all(&root);
}
