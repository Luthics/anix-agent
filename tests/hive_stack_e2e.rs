use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use anix_hive::ServiceSection;
use anix_hive::{
    HiveStackConfig, MaildirEnvelope, MaildirHeaders, SpawnerSection, maildir, run_stack,
};
use uuid::Uuid;

fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn stack_up_runs_daemon_spawner_and_sidecar_and_shuts_down_cleanly() {
    let root = temp_dir("anix-hive-stack");
    #[cfg(unix)]
    let marker = root.join("sidecar.txt");
    let reply_dir = root.join("reply");
    maildir::ensure_maildir(&reply_dir).unwrap();

    #[cfg(unix)]
    let services = vec![ServiceSection {
        name: "mock-sidecar".into(),
        command: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "printf '%s|%s|%s\\n' \"$$\" \"$ANIX_HIVE\" \"{{inbox}}\" > '{}'; trap 'exit 0' TERM INT; while :; do sleep 1; done",
                marker.display()
            ),
        ],
        env: Default::default(),
        cwd: None,
        enabled: true,
        restart: false,
    }];
    #[cfg(not(unix))]
    let services = Vec::new();

    let cfg = HiveStackConfig {
        node_id: "stack-node".into(),
        state_dir: root.clone(),
        inbox: None,
        peers: None,
        peers_dir: None,
        plugins_dir: None,
        listen: Some("127.0.0.1:0".into()),
        advertise: None,
        lan_hint: None,
        token: None,
        identity_dir: None,
        acl: Vec::new(),
        seeds: Vec::new(),
        relay: None,
        relays: Vec::new(),
        direct_reachable: None,
        labels: Default::default(),
        taints: Vec::new(),
        join_md: None,
        poll_ms: 20,
        max_attempts: 2,
        default_timeout_ms: 10_000,
        verbose: false,
        spawner: SpawnerSection {
            enabled: true,
            max_agents: 2,
            ..Default::default()
        },
        webui: Default::default(),
        deployments: Vec::new(),
        services,
    };

    let inbox_dir = cfg.resolved_inbox();
    let peers_dir = cfg.resolved_peers_dir();
    let spawner_card = peers_dir.join("spawner-stack-node.toml");

    let shutdown = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&shutdown);
    let handle = thread::spawn(move || run_stack(cfg, stop_clone));

    // Wait for spawner peer card and sidecar marker to appear.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let spawner_ok = spawner_card.is_file();
        #[cfg(unix)]
        let sidecar_ok = marker.is_file() && fs::metadata(&marker).is_ok_and(|m| m.len() > 0);
        #[cfg(not(unix))]
        let sidecar_ok = true;
        if spawner_ok && sidecar_ok {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        spawner_card.is_file(),
        "spawner peer card should be auto-registered"
    );

    #[cfg(unix)]
    let sidecar_pid: i32 = {
        let content = fs::read_to_string(&marker).expect("read sidecar marker");
        let parts: Vec<&str> = content.trim().split('|').collect();
        assert_eq!(parts.len(), 3, "unexpected sidecar marker: {content}");
        assert_eq!(parts[1], inbox_dir.display().to_string());
        assert_eq!(parts[2], inbox_dir.display().to_string());
        parts[0].parse().expect("parse sidecar pid")
    };

    // Route a real `catalog` request to `cap://spawn.stack-node` through the unified gateway inbox.
    let mut headers = MaildirHeaders {
        message_id: Some("req-cat-1".into()),
        reply_to: Some(reply_dir.display().to_string()),
        from: Some("stack-test".into()),
        ..Default::default()
    };
    headers
        .extra
        .insert("to".into(), "cap://spawn.stack-node".into());
    headers.extra.insert("hop-limit".into(), "3".into());
    maildir::deliver_maildir(
        &inbox_dir,
        &MaildirEnvelope {
            headers,
            body: r#"{"op":"catalog"}"#.into(),
        },
    )
    .expect("deliver catalog request");

    let mut reply_body = None;
    let reply_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < reply_deadline {
        if let Ok(msgs) = maildir::claim_new(&reply_dir)
            && let Some(first) = msgs.into_iter().next()
        {
            reply_body = Some(first.envelope.body);
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let body = reply_body.expect("expected routed catalog reply from in-process spawner");
    assert!(
        body.contains("\"ok\":true") || body.contains("\"ok\": true"),
        "unexpected catalog reply: {body}"
    );

    // Trigger unified graceful shutdown and verify threads + sidecar + peer card clean up.
    shutdown.store(true, Ordering::Release);
    handle
        .join()
        .expect("stack thread join")
        .expect("stack exited cleanly");

    assert!(
        !spawner_card.exists(),
        "spawner peer card must be cleaned up on shutdown"
    );

    #[cfg(unix)]
    {
        // Confirm sidecar child process was cleanly terminated.
        let alive = unsafe { libc::kill(sidecar_pid, 0) } == 0;
        assert!(!alive, "sidecar pid {sidecar_pid} should be terminated");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_tree_exposes_grouped_hive_and_hides_internal_plumbing() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_anix-agent");

    let top = Command::new(bin)
        .arg("--help")
        .output()
        .expect("top --help");
    assert!(top.status.success());
    let top_out = String::from_utf8_lossy(&top.stdout);
    assert!(top_out.contains("session"));
    assert!(top_out.contains("hive"));
    assert!(top_out.contains("acp"));
    assert!(
        !top_out.contains("  approve-wrap"),
        "internal approve-wrap subcommand should be hidden from top-level help"
    );

    let hive = Command::new(bin)
        .args(["hive", "--help"])
        .output()
        .expect("hive --help");
    assert!(hive.status.success());
    let hive_out = String::from_utf8_lossy(&hive.stdout);
    for expected in [
        "status", "join", "exec", "notify", "inbox", "ping", "auth", "deploy", "debug",
    ] {
        assert!(
            hive_out.contains(expected),
            "missing hive subcommand `{expected}`"
        );
    }

    let acp = Command::new(bin)
        .args(["acp", "--help"])
        .output()
        .expect("acp --help");
    assert!(acp.status.success());
    let acp_out = String::from_utf8_lossy(&acp.stdout);
    assert!(acp_out.contains("list"));
    assert!(acp_out.contains("run"));
    assert!(acp_out.contains("probe"));
    assert!(
        !acp_out.contains("bridge"),
        "internal acp bridge should be hidden"
    );
    assert!(
        !acp_out.contains("mcp"),
        "internal acp mcp should be hidden"
    );
}
