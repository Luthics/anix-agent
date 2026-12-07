use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::thread;
use std::time::Duration;

use anix_hive::{
    AgentSpawner, DaemonConfig, Endpoint, HiveGateway, MaildirEnvelope, MaildirHeaders, PeerCard,
    SpawnerConfig, maildir,
};
use uuid::Uuid;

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

    let token = Some("secret-mesh-token".to_string());

    // Start Mac seed gateway on an ephemeral local port.
    let mut mac_gw = HiveGateway::open(DaemonConfig {
        node_id: "mac-host".into(),
        inbox_dir: mac_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        token: token.clone(),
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

    // Regression test: split HTTP headers and body across delayed TCP segments (must NOT 400 truncated body).
    {
        let body = r#"{"node_id":"split-probe","advertise":"127.0.0.1:19999","capabilities":[],"os":"test","arch":"x86_64"}"#;
        let head = format!(
            "POST /v1/gossip HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Hive-Token: secret-mesh-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut s = TcpStream::connect(mac_addr).unwrap();
        s.write_all(head.as_bytes()).unwrap();
        s.flush().unwrap();
        thread::sleep(Duration::from_millis(30));
        s.write_all(body.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "split TCP body should succeed, got: {resp}"
        );
    }

    // Start Windows-style PC gateway pointing --seed at Mac gateway.
    let mut pc_gw = HiveGateway::open(DaemonConfig {
        node_id: "win-pc".into(),
        inbox_dir: pc_inbox.clone(),
        listen_addr: Some("127.0.0.1:0".into()),
        token: token.clone(),
        seeds: vec![format!("hive://{mac_addr}")],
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

    // 3. Verify GET /v1/topology exposes peers, pheromones, and recent routing events.
    let mut topo_stream = TcpStream::connect(mac_addr).unwrap();
    topo_stream
        .write_all(
            b"GET /v1/topology HTTP/1.1\r\nHost: localhost\r\nX-Hive-Token: secret-mesh-token\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut topo_resp = String::new();
    topo_stream.read_to_string(&mut topo_resp).unwrap();
    assert!(topo_resp.starts_with("HTTP/1.1 200 OK"), "got: {topo_resp}");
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
