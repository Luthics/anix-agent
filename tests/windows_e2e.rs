#![cfg(windows)]
//! Native Windows end-to-end tests for `anix-agent` (Layer 3):
//! 1. Loopback token-authenticated `ApprovalServer` + `anix-agent approve-wrap`
//!    (Allow, Edit, Deny exit 126, Fail-Closed exit 75, and unauthenticated peer rejection)
//! 2. `WorkerHandle::spawn` streaming live `anix.exe` trace events over overlapped `ANIX_TRACE_PIPE`
//! 3. Windows platform helpers (`canonicalize_display` verbatim prefix stripping & telemetry)

use std::fs;
use std::io::Write;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anix_agent::approve::{ApprovalResponseWire, ApprovalServer, PendingApproval};
use anix_agent::platform::{
    StopSignal, canonicalize_display, detect_hostname, local_time_hm_hms, local_tz_offset_secs,
    sample_cpu_pct, sample_mem_pct,
};
use anix_agent::worker::{WorkerEvent, WorkerHandle, WorkerMessage, WorkerSpec};

fn anix_agent_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_anix-agent"))
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "anix-agent-win-{tag}-{}-{}",
        std::process::id(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn approve_wrap_loopback_ipc_allow_edit_deny_fail_closed_and_auth() {
    let root = make_temp_dir("approve-wrap");
    let (req_tx, req_rx) = mpsc::channel::<PendingApproval>();
    let server = ApprovalServer::start(&root, move |pending| {
        let _ = req_tx.send(pending);
    })
    .expect("start Windows loopback approval server");

    let bin = anix_agent_bin();
    let ipc = server.socket_path().to_path_buf();

    // 0. Unauthenticated loopback peer with invalid token must be dropped before reaching `on_request`.
    let desc = fs::read_to_string(&ipc).expect("read ipc descriptor");
    let addr = desc.split_whitespace().next().expect("loopback addr");
    {
        let mut rogue = TcpStream::connect(addr).expect("connect loopback");
        let _ = write!(
            rogue,
            "AUTH wrong-token\n{{\"worker_id\":\"evil\",\"cmd\":\"whoami\",\"cwd\":\".\"}}\n"
        );
        let _ = rogue.flush();
    }
    assert!(
        req_rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "unauthenticated peer must never trigger an approval request"
    );

    let shell_cmd = if Command::new("pwsh.exe").arg("--version").output().is_ok() {
        "pwsh.exe"
    } else {
        "powershell.exe"
    };

    // 1. Allow unchanged
    let bin1 = bin.clone();
    let ipc1 = ipc.clone();
    let h1 = std::thread::spawn(move || {
        Command::new(&bin1)
            .args([
                "approve-wrap",
                "--ipc",
                &ipc1.display().to_string(),
                "--worker-id",
                "main",
                "--",
                shell_cmd,
                "-NoProfile",
                "-c",
                "Write-Output 'allowed-win-ok'",
            ])
            .output()
            .expect("run approve-wrap allow")
    });
    let pending = req_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive allow request");
    assert_eq!(pending.worker_id, "main");
    let orig_cmd = pending.cmd.clone();
    pending.allow(orig_cmd);
    let out1 = h1.join().expect("join allow");
    assert!(
        out1.status.success(),
        "allow failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out1.stdout).contains("allowed-win-ok"),
        "stdout: {}",
        String::from_utf8_lossy(&out1.stdout)
    );

    // 2. Edit command before allow
    let bin2 = bin.clone();
    let ipc2 = ipc.clone();
    let h2 = std::thread::spawn(move || {
        Command::new(&bin2)
            .args([
                "approve-wrap",
                "--ipc",
                &ipc2.display().to_string(),
                "--worker-id",
                "main",
                "--",
                shell_cmd,
                "-NoProfile",
                "-c",
                "Write-Output 'original'",
            ])
            .output()
            .expect("run approve-wrap edit")
    });
    let pending2 = req_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive edit request");
    pending2.allow("Write-Output 'edited-win-ok'".into());
    let out2 = h2.join().expect("join edit");
    assert!(out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stdout).contains("edited-win-ok"));

    // 3. Deny -> exit 126
    let bin3 = bin.clone();
    let ipc3 = ipc.clone();
    let h3 = std::thread::spawn(move || {
        Command::new(&bin3)
            .args([
                "approve-wrap",
                "--ipc",
                &ipc3.display().to_string(),
                "--worker-id",
                "main",
                "--",
                shell_cmd,
                "-c",
                "Remove-Item foo",
            ])
            .output()
            .expect("run approve-wrap deny")
    });
    let pending3 = req_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive deny request");
    pending3.deny("blocked by user");
    let out3 = h3.join().expect("join deny");
    assert_eq!(out3.status.code(), Some(126));
    assert!(String::from_utf8_lossy(&out3.stdout).contains("blocked by user"));

    // 4. Fail-Closed on missing IPC file -> exit 75
    let missing_ipc = root.join("nonexistent.ipc");
    let out4 = Command::new(&bin)
        .args([
            "approve-wrap",
            "--ipc",
            &missing_ipc.display().to_string(),
            "--worker-id",
            "main",
            "--",
            shell_cmd,
            "-c",
            "Write-Output 'nope'",
        ])
        .output()
        .expect("run approve-wrap fail-closed");
    assert_eq!(out4.status.code(), Some(75));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn worker_handle_streams_anix_trace_events_over_windows_named_pipe() {
    let Ok(anix_bin) = anix_agent::session::resolve_anix_bin(None) else {
        // Skip if Layer 1 `anix.exe` is not installed yet.
        return;
    };
    let root = make_temp_dir("worker-trace");
    let inbox = root.join("inbox");
    let wal = root.join("sess.ctx.jsonl");
    let agent = root.join("dummy.agent");
    fs::write(
        &agent,
        "---\nname: win-trace-test\nprovider: openai-responses\nmodel: mock\nshell: none\n---\nTest.\n",
    )
    .expect("write agent");

    let cfg = root.join("config.toml");
    fs::write(
        &cfg,
        "[defaults]\nprovider = \"openai-responses\"\nshell = \"none\"\n[providers.openai-responses]\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key = \"dummy\"\n",
    )
    .expect("write config");

    let server = ApprovalServer::start(&root, |p| {
        p.deny("unused");
    })
    .expect("start server");

    let (tx, rx) = mpsc::channel::<WorkerMessage>();
    let spec = WorkerSpec {
        id: "main".into(),
        session_id: "s-win-e2e".into(),
        anix_bin,
        self_exe: Some(anix_agent_bin()),
        agent_path: agent,
        wal_path: wal,
        inbox_dir: inbox,
        approve_sock: server.socket_path().to_path_buf(),
        cwd: root.clone(),
        config_file: Some(cfg),
        provider: None,
        model: None,
        base_shell: Some("none".into()),
        reasoning_effort: None,
        effort_params: None,
        max_tokens: None,
        max_turns: None,
        sandbox: None,
        leaf: None,
        notify_dir: None,
        idle_timeout_secs: 30,
        acp_profile: None,
        acp_bin: None,
        acp_resume_session: None,
        acp_log_path: None,
        acp_mode: None,
        acp_mux_sock: None,
        hive_inbox: None,
        host_web_sock: None,
        is_delegated: false,
    };

    let mut handle = WorkerHandle::spawn(spec, tx).expect("spawn anix worker");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_run_start = false;
    let mut saw_idle = false;
    while Instant::now() < deadline && !(saw_run_start && saw_idle) {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem.min(Duration::from_millis(200))) {
            Ok(msg) => match msg.event {
                WorkerEvent::RunStart { .. } => saw_run_start = true,
                WorkerEvent::Idle { .. } => saw_idle = true,
                _ => {}
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    handle.stop(StopSignal::Terminate);
    assert!(
        saw_run_start,
        "expected RunStart trace event over ANIX_TRACE_PIPE"
    );
    assert!(saw_idle, "expected Idle trace event over ANIX_TRACE_PIPE");

    // Verify wire enum is accessible.
    let _ = ApprovalResponseWire::Deny {
        reason: "ok".into(),
    };
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn windows_platform_display_paths_and_telemetry_work() {
    let root = make_temp_dir("platform");
    let clean = canonicalize_display(&root);
    let clean_str = clean.to_string_lossy();
    assert!(
        !clean_str.starts_with(r"\\?\"),
        "canonicalize_display must strip verbatim prefix, got: {clean_str}"
    );
    assert!(clean.is_dir());

    assert!(!detect_hostname().is_empty());
    let (hm, hms) = local_time_hm_hms();
    assert_eq!(hm.len(), 5);
    assert_eq!(hms.len(), 8);

    let tz = local_tz_offset_secs(0);
    assert!(
        (-14 * 3600..=14 * 3600).contains(&tz),
        "unexpected tz offset: {tz}"
    );

    let mem = sample_mem_pct().expect("Windows GlobalMemoryStatusEx");
    assert!(mem <= 100);

    // Prime and sample CPU delta cleanly.
    let _ = sample_cpu_pct(None);
    std::thread::sleep(Duration::from_millis(30));
    if let Some(cpu) = sample_cpu_pct(None) {
        assert!(cpu <= 100);
    }

    let _ = fs::remove_dir_all(&root);
}
