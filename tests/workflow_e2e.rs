//! End-to-end POSIX Durable Workflow integration tests exercising the compiled `anix-agent` binary:
//! 1. Goal-loop (`until wf step verify --keep-exit`), parallel distinct keys (`& wait`),
//!    process-tree suspend on `wf ask --suspend`, `wf answer --resume`, and zero-reexecution replay.
//! 2. Fail-fast `drift_detected` on mutated argv/stdin + explicit `wf resume --from-drift --dry-run`
//!    and `--from-drift` recovery.
//! 3. Hard nesting guard (`wf step` inside active `wf step` rejected) & concurrent duplicate key
//!    fail-fast.

#[cfg(unix)]
mod unix_e2e {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use uuid::Uuid;

    fn bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_anix-agent"))
    }

    fn write_exec_script(path: &Path, content: &str) {
        fs::write(path, content).expect("write script");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }

    #[test]
    fn wf_goal_loop_parallel_suspend_answer_and_replay_executes_each_step_once() {
        let tmp =
            std::env::temp_dir().join(format!("anix-wf-e2e-goal-{}", Uuid::new_v4().simple()));
        let wf_home = tmp.join("wf-home");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();

        let script = work.join("goal.sh");
        let agent = bin();
        write_exec_script(
            &script,
            &format!(
                r#"#!/usr/bin/env sh
# --- anix-workflow ---
# name: goal-e2e
# description: End-to-end goal loop + parallel + ask suspend
# ---
set -eu

ANIX="{agent}"
COUNTER="{work}/counter.txt"
TRACE="{work}/trace.log"

# 1. Goal verification loop with `--keep-exit`: fails round 1, passes round 2.
until "$ANIX" wf step verify --keep-exit -- sh -c 'test -f "{work}/fixed.flag"'; do
  "$ANIX" wf step fix -- sh -c 'echo fix >> "{work}/trace.log"; touch "{work}/fixed.flag"; echo fixed-ok'
done

# 2. Parallel distinct keys (`& wait`) must never collide or false-drift.
"$ANIX" wf step audit-a -- sh -c 'echo a >> "{work}/trace.log"; echo out-a' > "{work}/a.out" &
p1=$!
"$ANIX" wf step audit-b -- sh -c 'echo b >> "{work}/trace.log"; echo out-b' > "{work}/b.out" &
p2=$!
wait "$p1" "$p2"

# 3. Suspend via process-tree kill (`--suspend`), even inside `choice=$(...)`!
choice=$("$ANIX" wf ask confirm --choices Ship,Hold --suspend "Ship release?")
echo "after-ask:$choice" >> "$COUNTER"

"$ANIX" wf step release -- sh -c "echo released:$choice >> '$TRACE'; echo shipped:$choice"
"#,
                agent = agent.display(),
                work = work.display(),
            ),
        );

        // First run: completes verify#1 (exit 1) -> fix#1 -> verify#2 (exit 0) -> audit-a/b -> suspends at ask!
        let out1 = Command::new(&agent)
            .args(["wf", "run", "--json"])
            .arg(&script)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .expect("run wf 1");
        assert_eq!(
            out1.status.code(),
            Some(75),
            "suspended ask must exit 75: stdout={} stderr={}",
            String::from_utf8_lossy(&out1.stdout),
            String::from_utf8_lossy(&out1.stderr)
        );
        // Script MUST NOT have executed past `choice=$(wf ask ...)`!
        assert!(
            !work.join("counter.txt").exists(),
            "runner must kill script process tree before lines after wf ask run"
        );
        let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).expect("valid JSON");
        let run_id = j1["run_id"].as_str().expect("run_id").to_owned();
        assert_eq!(j1["status"], "waiting");

        // Answer `Ship` and resume!
        let out2 = Command::new(&agent)
            .args(["wf", "answer", &run_id, "Ship", "--resume", "--json"])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .expect("answer + resume");
        assert!(
            out2.status.success(),
            "resume after answer failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out2.stdout),
            String::from_utf8_lossy(&out2.stderr)
        );
        let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).expect("valid JSON");
        assert_eq!(j2["status"], "completed");

        // Verify replay did NOT re-execute fix, audit-a, audit-b, and executed release exactly once!
        let trace = fs::read_to_string(work.join("trace.log")).expect("trace log");
        let lines: Vec<&str> = trace.lines().collect();
        assert_eq!(
            lines.iter().filter(|&&l| l == "fix").count(),
            1,
            "fix#1 must execute exactly once across replay: {lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|&&l| l == "a").count(),
            1,
            "audit-a#1 must execute exactly once: {lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|&&l| l == "b").count(),
            1,
            "audit-b#1 must execute exactly once: {lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|&&l| l == "released:Ship").count(),
            1,
            "release#1 must observe resolved ask answer: {lines:?}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wf_drift_fails_fast_by_default_and_from_drift_recovers_after_reload() {
        let tmp =
            std::env::temp_dir().join(format!("anix-wf-e2e-drift-{}", Uuid::new_v4().simple()));
        let wf_home = tmp.join("wf-home");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();

        let script = work.join("drift.sh");
        let agent = bin();
        write_exec_script(
            &script,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
ANIX="{agent}"
"$ANIX" wf step s1 -- sh -c 'echo s1 >> "{work}/log.txt"; echo one'
"$ANIX" wf step s2 -- sh -c 'echo s2-v1 >> "{work}/log.txt"; echo two'
"$ANIX" wf step s3 -- sh -c 'exit 1'
"#,
                agent = agent.display(),
                work = work.display(),
            ),
        );

        let out1 = Command::new(&agent)
            .args(["wf", "run", "--json"])
            .arg(&script)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(!out1.status.success());
        let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
        let run_id = j1["run_id"].as_str().unwrap().to_owned();
        assert_eq!(j1["status"], "failed");

        // Now modify s2 AND fix s3 on disk, then `--reload` without `--from-drift` -> MUST fail-fast with `drift_detected`!
        write_exec_script(
            &script,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
ANIX="{agent}"
"$ANIX" wf step s1 -- sh -c 'echo s1 >> "{work}/log.txt"; echo one'
"$ANIX" wf step s2 -- sh -c 'echo s2-v2 >> "{work}/log.txt"; echo two-v2'
"$ANIX" wf step s3 -- sh -c 'echo s3-ok >> "{work}/log.txt"; echo three'
"#,
                agent = agent.display(),
                work = work.display(),
            ),
        );

        let out2 = Command::new(&agent)
            .args(["wf", "resume", &run_id, "--reload", "--json"])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert_eq!(out2.status.code(), Some(2));
        let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
        assert_eq!(j2["status"], "drift_detected");
        assert_eq!(j2["drift"]["step_id"], "s2#1");

        // Dry-run shows s2#1 affected without mutating.
        let dry = Command::new(&agent)
            .args([
                "wf",
                "resume",
                &run_id,
                "--from-drift",
                "--dry-run",
                "--json",
            ])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(dry.status.success());
        let jdry: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
        assert_eq!(jdry["affected_steps"], serde_json::json!(["s2#1"]));

        // Explicit `--from-drift` replays s1#1 from cache, re-runs s2#1 (v2) + s3#1 (fixed)!
        let out3 = Command::new(&agent)
            .args(["wf", "resume", &run_id, "--from-drift", "--json"])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(out3.status.success());
        let j3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
        assert_eq!(j3["status"], "completed");

        let log = fs::read_to_string(work.join("log.txt")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines, vec!["s1", "s2-v1", "s2-v2", "s3-ok"]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wf_rejects_nested_step_and_concurrent_duplicate_key() {
        let tmp =
            std::env::temp_dir().join(format!("anix-wf-e2e-guard-{}", Uuid::new_v4().simple()));
        let wf_home = tmp.join("wf-home");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();
        let agent = bin();

        // 1. Nested `wf step` inside active `wf step` -> MUST fail with exit 2.
        let nested = work.join("nested.sh");
        write_exec_script(
            &nested,
            &format!(
                "#!/usr/bin/env sh\nset -eu\n\"{}\" wf step outer -- \"{}\" wf step inner -- echo hi\n",
                agent.display(),
                agent.display()
            ),
        );
        let out_n = Command::new(&agent)
            .args(["wf", "run"])
            .arg(&nested)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(!out_n.status.success());
        let stderr_n = String::from_utf8_lossy(&out_n.stderr);
        assert!(
            stderr_n.contains("nested `wf step`"),
            "expected nesting guard error, got: {stderr_n}"
        );

        // 2. Concurrent duplicate step key (`same` & `same`) -> MUST fail fast!
        let dup = work.join("dup.sh");
        write_exec_script(
            &dup,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
ANIX="{agent}"
"$ANIX" wf step dupkey -- sleep 1 &
p1=$!
sleep 0.15
if "$ANIX" wf step dupkey -- echo second; then
  wait "$p1"
  exit 0
else
  code=$?
  wait "$p1" || true
  exit "$code"
fi
"#,
                agent = agent.display()
            ),
        );
        let out_d = Command::new(&agent)
            .args(["wf", "run"])
            .arg(&dup)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(!out_d.status.success());
        let stderr_d = String::from_utf8_lossy(&out_d.stderr);
        assert!(
            stderr_d.contains("concurrent duplicate step key"),
            "expected concurrent duplicate key error, got: {stderr_d}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wf_wait_suspends_cleanly_and_enable_refuses_agent_context() {
        let tmp =
            std::env::temp_dir().join(format!("anix-wf-e2e-m2m3-{}", Uuid::new_v4().simple()));
        let wf_home = tmp.join("wf-home");
        let wf_cfg = tmp.join("workflows.toml");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();
        let agent = bin();

        let script = work.join("timer.sh");
        write_exec_script(
            &script,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
ANIX="{agent}"
"$ANIX" wf step before -- sh -c 'echo before >> "{work}/trace.log"; echo b'
"$ANIX" wf wait cooldown --for 1s --suspend
"$ANIX" wf step after -- sh -c 'echo after >> "{work}/trace.log"; echo a'
"#,
                agent = agent.display(),
                work = work.display(),
            ),
        );

        // 1. Run suspends at `wf wait --suspend` (exit 75) without running `after`.
        let out1 = Command::new(&agent)
            .args(["wf", "run", "--json"])
            .arg(&script)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert_eq!(out1.status.code(), Some(75));
        let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
        let run_id = j1["run_id"].as_str().unwrap().to_owned();
        assert_eq!(j1["status"], "waiting");

        // Wait 1.2s, complete due wait via store API (same path daemon supervisor uses), then resume!
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let store = anix_workflow::store::RunStore::from_root(wf_home.join("runs"));
        assert!(
            anix_workflow::wait::complete_due_wait(&store, &run_id).unwrap(),
            "due timer must complete cleanly"
        );

        let out2 = Command::new(&agent)
            .args(["wf", "resume", &run_id, "--json"])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(out2.status.success());
        let trace = fs::read_to_string(work.join("trace.log")).unwrap();
        let lines: Vec<&str> = trace.lines().collect();
        assert_eq!(
            lines,
            vec!["before", "after"],
            "`before` must replay from cache without re-running after timer wake"
        );

        // 2. `wf enable` inside an agent session MUST be rejected (exit 77).
        let blocked = Command::new(&agent)
            .args([
                "wf",
                "enable",
                "--schedule",
                "0 9 * * *",
                "--webhook",
                "ci-hook",
            ])
            .arg(&script)
            .env("ANIX_WF_CONFIG", &wf_cfg)
            .env("ANIX_SESSION_ID", "s-agent-untrusted")
            .output()
            .unwrap();
        assert_eq!(blocked.status.code(), Some(77));
        assert!(!wf_cfg.exists());

        // 3. Local human admin `wf enable` writes config; `wf triggers --json` redacts secret.
        let allowed = Command::new(&agent)
            .args([
                "wf",
                "enable",
                "--schedule",
                "0 9 * * *",
                "--webhook",
                "ci-hook",
                "--hive-allow",
                "node:esp32-s3",
                "--json",
            ])
            .arg(&script)
            .env("ANIX_WF_CONFIG", &wf_cfg)
            .env_remove("ANIX_SESSION_ID")
            .env_remove("ANIX_WF_RUN_ID")
            .env_remove("ANIX_AGENT")
            .output()
            .unwrap();
        assert!(
            allowed.status.success(),
            "wf enable failed: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        let triggers = Command::new(&agent)
            .args(["wf", "triggers", "--json"])
            .env("ANIX_WF_CONFIG", &wf_cfg)
            .output()
            .unwrap();
        assert!(triggers.status.success());
        let trig_str = String::from_utf8_lossy(&triggers.stdout);
        assert!(trig_str.contains("ci-hook"));
        assert!(
            !trig_str.contains("whsec_"),
            "wf triggers --json must never leak webhook secret"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wf_strips_anix_session_id_from_script_env_while_recording_run_parent() {
        let tmp =
            std::env::temp_dir().join(format!("anix-wf-e2e-iso-env-{}", Uuid::new_v4().simple()));
        let wf_home = tmp.join("wf-home");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();

        let script = work.join("check-env.sh");
        let agent = bin();
        write_exec_script(
            &script,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
echo "child_sid=${{ANIX_SESSION_ID:-UNSET}}" > "{work}/env.txt"
"#,
                work = work.display()
            ),
        );

        let out = Command::new(&agent)
            .args(["wf", "run", "--json"])
            .arg(&script)
            .env("ANIX_WF_HOME", &wf_home)
            .env("ANIX_SESSION_ID", "s-orchestrator-999")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "wf run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let run_id = j["run_id"].as_str().unwrap();

        // Run meta remembers the orchestrator session for workflow lifecycle wakeups,
        // while the workflow script itself MUST NOT inherit ANIX_SESSION_ID.
        let store = anix_workflow::store::RunStore::from_root(wf_home.join("runs"));
        let meta = store.load_meta(run_id).unwrap();
        assert_eq!(
            meta.parent_session_id.as_deref(),
            Some("s-orchestrator-999")
        );
        let observed = fs::read_to_string(work.join("env.txt")).unwrap();
        assert_eq!(observed.trim(), "child_sid=UNSET");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wf_wait_session_suspend_wakeup_and_timeout_replay() {
        let tmp =
            std::env::temp_dir().join(format!("anix-wf-e2e-wait-sess-{}", Uuid::new_v4().simple()));
        let wf_home = tmp.join("wf-home");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();

        let script = work.join("wait-sess.sh");
        let agent = bin();
        write_exec_script(
            &script,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
ANIX="{agent}"
"$ANIX" wf step before -- sh -c 'echo before >> "{work}/log.txt"'
"$ANIX" wf wait exec-turn --session s-mock-exec --max 2h --suspend
"$ANIX" wf step after -- sh -c 'echo after >> "{work}/log.txt"'
"#,
                agent = agent.display(),
                work = work.display()
            ),
        );

        let out1 = Command::new(&agent)
            .args(["wf", "run", "--json"])
            .arg(&script)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert_eq!(out1.status.code(), Some(75));
        let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
        let run_id = j1["run_id"].as_str().unwrap().to_owned();
        assert_eq!(j1["status"], "waiting");
        assert_eq!(j1["waiting_session"]["session_id"], "s-mock-exec");
        assert_eq!(j1["waiting_session"]["step_id"], "exec-turn#1");

        // Premature manual resume while waiting_session is still pending refuses with exit 75.
        let blocked = Command::new(&agent)
            .args(["wf", "resume", &run_id])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert_eq!(blocked.status.code(), Some(75));

        // Simulate daemon supervisor observing `s-mock-exec` become idle.
        let store = anix_workflow::store::RunStore::from_root(wf_home.join("runs"));
        assert!(anix_workflow::wait::complete_session_wait(&store, &run_id, "idle", 0).unwrap());

        let out2 = Command::new(&agent)
            .args(["wf", "resume", &run_id, "--json"])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(
            out2.status.success(),
            "resume failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out2.stdout),
            String::from_utf8_lossy(&out2.stderr)
        );
        let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
        assert_eq!(j2["status"], "completed");

        let lines: Vec<String> = fs::read_to_string(work.join("log.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines, vec!["before", "after"]);

        // Also test timeout exit code (124) replay fidelity.
        let script_to = work.join("wait-timeout.sh");
        write_exec_script(
            &script_to,
            &format!(
                r#"#!/usr/bin/env sh
set -eu
ANIX="{agent}"
set +e
"$ANIX" wf wait slow-turn --session s-slow --max 10s --suspend
rc=$?
set -e
echo "wait_rc=$rc" > "{work}/timeout_rc.txt"
"#,
                agent = agent.display(),
                work = work.display()
            ),
        );
        let t1 = Command::new(&agent)
            .args(["wf", "run", "--json"])
            .arg(&script_to)
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert_eq!(t1.status.code(), Some(75));
        let tj1: serde_json::Value = serde_json::from_slice(&t1.stdout).unwrap();
        let trun = tj1["run_id"].as_str().unwrap().to_owned();
        assert!(anix_workflow::wait::complete_session_wait(&store, &trun, "timeout", 124).unwrap());
        let t2 = Command::new(&agent)
            .args(["wf", "resume", &trun, "--json"])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(t2.status.success());
        assert_eq!(
            fs::read_to_string(work.join("timeout_rc.txt"))
                .unwrap()
                .trim(),
            "wait_rc=124"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wf_execute_audit_loop_example_runs_end_to_end_with_mock_daemon() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Default)]
        struct MockState {
            exec_dispatches: usize,
            exec_busy: bool,
            exec_last_prompt: String,
            audit_creates: usize,
            audit_repairs: usize,
            audit_prompts: Vec<String>,
            audit_parent_checks: Vec<(bool, Option<String>, Option<String>)>,
        }

        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let tmp = PathBuf::from(format!("/tmp/awf-al-{short_id}"));
        let wf_home = tmp.join("wf-home");
        let work = tmp.join("work");
        fs::create_dir_all(&work).unwrap();

        let host_sock = tmp.join("host.sock");
        let web_sock = tmp.join("host.web.sock");
        let listener = UnixListener::bind(&web_sock).expect("bind mock web sock");
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(Mutex::new(MockState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let srv_state = Arc::clone(&state);
        let srv_stop = Arc::clone(&stop);
        let marker_path = work.join("marker.ok");
        let srv_marker = marker_path.clone();

        let server_handle = std::thread::spawn(move || {
            while !srv_stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_owned();
                let path = parts.next().unwrap_or("/").to_owned();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let body_json: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}));

                let (status, resp_json) = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/sessions") => (
                        200,
                        serde_json::json!([
                            { "id": "s-exec-1", "title": "Executor" }
                        ]),
                    ),
                    ("GET", p) if p.starts_with("/api/sessions/s-exec-1") => {
                        let st = srv_state.lock().unwrap();
                        (
                            200,
                            serde_json::json!({
                                "session_id": "s-exec-1",
                                "title": "Executor",
                                "cwd": "/tmp",
                                "workers": [{
                                    "worker_id": "main",
                                    "busy": st.exec_busy,
                                    "queued_prompts": [],
                                    "last_exit_code": 0
                                }],
                                "pending_approvals": [],
                                "pending_elicitations": [],
                                "timeline": {
                                    "total_items": 3,
                                    "items": [
                                        { "seq": 1, "id": "u1", "ts": "2026-12-19T00:00:01Z", "kind": "user_message", "text": st.exec_last_prompt },
                                        {
                                            "seq": 2, "id": "t1", "ts": "2026-12-19T00:00:02Z",
                                            "kind": "tool_call", "tool_call_id": "tc-exec-1", "worker_id": "main",
                                            "name": "run_command", "cmd": "sleep 20 && touch marker.ok",
                                            "exit_code": 0, "duration_ms": 20010, "running": false
                                        },
                                        { "seq": 3, "id": "a1", "ts": "2026-12-19T00:00:22Z", "kind": "assistant_message", "text": format!("executor-reply-round-{}", st.exec_dispatches) }
                                    ]
                                }
                            }),
                        )
                    }
                    ("POST", "/api/sessions/s-exec-1/send") => {
                        let mut st = srv_state.lock().unwrap();
                        st.exec_dispatches += 1;
                        st.exec_last_prompt = body_json["text"].as_str().unwrap_or("").to_owned();
                        if st.exec_dispatches == 1 {
                            // Round 1: executor stays busy (forces `wf wait --session` to suspend!)
                            // and forgets to create `marker.ok`.
                            st.exec_busy = true;
                        } else {
                            // Round 2: executor creates `marker.ok` and finishes immediately (fast-path idle).
                            let _ = fs::write(&srv_marker, "verified\n");
                            st.exec_busy = false;
                        }
                        (
                            200,
                            serde_json::json!({
                                "ok": true,
                                "status": if st.exec_busy { "running" } else { "idle" }
                            }),
                        )
                    }
                    ("POST", "/api/sessions/delegate") => {
                        let mut st = srv_state.lock().unwrap();
                        st.audit_creates += 1;
                        let no_parent = body_json["no_parent"].as_bool().unwrap_or(false);
                        let parent_sid = body_json["parent_session_id"].as_str().map(str::to_owned);
                        let wf_run = body_json["workflow_run_id"].as_str().map(str::to_owned);
                        st.audit_parent_checks.push((no_parent, parent_sid, wf_run));
                        st.audit_prompts
                            .push(body_json["task"].as_str().unwrap_or("").to_owned());
                        assert_eq!(body_json["policy"].as_str(), Some("auto"));

                        let sid = format!("s-audit-{}", st.audit_creates);
                        if st.audit_creates == 1 {
                            // Round 1 initial reply: intentionally invalid prose to test 1-turn repair!
                            (
                                200,
                                serde_json::json!({
                                    "ok": true,
                                    "id": sid,
                                    "status": "idle",
                                    "final_text": "Oops, not JSON yet — marker.ok is missing."
                                }),
                            )
                        } else {
                            // Round 2 audit: passes cleanly!
                            (
                                200,
                                serde_json::json!({
                                    "ok": true,
                                    "id": sid,
                                    "status": "idle",
                                    "final_text": r#"{"pass":true,"summary":"marker.ok verified","failed":[],"unverifiable":[]}"#
                                }),
                            )
                        }
                    }
                    ("POST", "/api/sessions/s-audit-1/send") => {
                        // Automatic schema repair turn for round 1 audit session!
                        let mut st = srv_state.lock().unwrap();
                        st.audit_repairs += 1;
                        (
                            200,
                            serde_json::json!({
                                "ok": true,
                                "status": "idle",
                                "final_text": r#"{"pass":false,"summary":"marker missing","failed":[{"item":"marker.ok","evidence":"file does not exist"}],"unverifiable":[]}"#
                            }),
                        )
                    }
                    _ => (
                        404,
                        serde_json::json!({ "ok": false, "error": format!("unhandled {method} {path}") }),
                    ),
                };

                let resp_body = resp_json.to_string();
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let agent = bin();
        let example_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("examples/workflows/execute-audit-loop.sh");
        assert!(example_script.is_file(), "example script must exist");

        let verify_cmd = format!("test -f '{}'", marker_path.display());

        // Step 1: Launch workflow -> pauses at `approve-milestone` gate.
        let r1 = Command::new(&agent)
            .args([
                "wf",
                "run",
                "--json",
                "--input",
                "executor_session=s-exec-1",
                "--input",
                "task=Create marker.ok file",
                "--input",
                &format!("verify_cmd={verify_cmd}"),
                "--input",
                "max_rounds=3",
                "--input",
                &format!("cwd={}", work.display()),
            ])
            .arg(&example_script)
            .env("ANIX_AGENT_BIN", &agent)
            .env("ANIX_WF_HOME", &wf_home)
            .env("ANIX_AGENT_SOCKET", &host_sock)
            .env("ANIX_WF_SUSPEND_ASKS", "1")
            .env("ANIX_SESSION_ID", "s-caller-should-not-leak")
            .output()
            .unwrap();
        assert_eq!(
            r1.status.code(),
            Some(75),
            "expected suspend at approve-milestone: stdout={} stderr={}",
            String::from_utf8_lossy(&r1.stdout),
            String::from_utf8_lossy(&r1.stderr)
        );
        let j1: serde_json::Value = serde_json::from_slice(&r1.stdout).unwrap();
        let run_id = j1["run_id"].as_str().unwrap().to_owned();
        assert_eq!(j1["waiting_ask"]["step_id"], "approve-milestone#1");

        // Step 2: Approve milestone -> dispatches round 1 -> suspends at durable `wf wait exec-turn`!
        let r2 = Command::new(&agent)
            .args(["wf", "answer", &run_id, "allow", "--resume", "--json"])
            .env("ANIX_AGENT_BIN", &agent)
            .env("ANIX_WF_HOME", &wf_home)
            .env("ANIX_AGENT_SOCKET", &host_sock)
            .env("ANIX_WF_SUSPEND_ASKS", "1")
            .output()
            .unwrap();
        assert_eq!(
            r2.status.code(),
            Some(75),
            "expected suspend at wf wait --session: stdout={} stderr={}",
            String::from_utf8_lossy(&r2.stdout),
            String::from_utf8_lossy(&r2.stderr)
        );
        let j2: serde_json::Value = serde_json::from_slice(&r2.stdout).unwrap();
        assert_eq!(j2["waiting_session"]["session_id"], "s-exec-1");
        assert_eq!(j2["waiting_session"]["step_id"], "exec-turn#1");

        // Step 3: Executor finishes round 1 -> supervisor completes wait -> runs verify (fails),
        // isolated audit#1 (invalid prose -> auto repair -> pass:false), dispatches round 2
        // (creates marker.ok, finishes idle fast-path), verify#2 (passes), isolated audit#2 (pass:true),
        // and pauses at `final-review` human sign-off!
        state.lock().unwrap().exec_busy = false;
        let store = anix_workflow::store::RunStore::from_root(wf_home.join("runs"));
        assert!(anix_workflow::wait::complete_session_wait(&store, &run_id, "idle", 0).unwrap());

        let r3 = Command::new(&agent)
            .args(["wf", "resume", &run_id, "--json"])
            .env("ANIX_AGENT_BIN", &agent)
            .env("ANIX_WF_HOME", &wf_home)
            .env("ANIX_AGENT_SOCKET", &host_sock)
            .env("ANIX_WF_SUSPEND_ASKS", "1")
            .output()
            .unwrap();
        assert_eq!(
            r3.status.code(),
            Some(75),
            "expected suspend at final-review: stdout={} stderr={}",
            String::from_utf8_lossy(&r3.stdout),
            String::from_utf8_lossy(&r3.stderr)
        );
        let j3: serde_json::Value = serde_json::from_slice(&r3.stdout).unwrap();
        assert_eq!(j3["waiting_ask"]["step_id"], "final-review#1");
        assert!(
            j3["waiting_ask"]["prompt"]
                .as_str()
                .unwrap_or("")
                .contains("Completed 2 round(s)"),
            "round count must not overshoot: {}",
            j3["waiting_ask"]["prompt"]
        );

        // Step 4: Human clicks Accept -> workflow completes!
        let r4 = Command::new(&agent)
            .args(["wf", "answer", &run_id, "Accept", "--resume", "--json"])
            .env("ANIX_AGENT_BIN", &agent)
            .env("ANIX_WF_HOME", &wf_home)
            .env("ANIX_AGENT_SOCKET", &host_sock)
            .env("ANIX_WF_SUSPEND_ASKS", "1")
            .output()
            .unwrap();
        assert!(
            r4.status.success(),
            "final accept failed: stdout={} stderr={}",
            String::from_utf8_lossy(&r4.stdout),
            String::from_utf8_lossy(&r4.stderr)
        );
        let j4: serde_json::Value = serde_json::from_slice(&r4.stdout).unwrap();
        assert_eq!(j4["status"], "completed");

        // Verify mock assertions: 2 executor dispatches (no duplicates across replay!),
        // 2 isolated read-only audits (`no_parent=true`, `parent_session_id=None`), 1 schema repair!
        {
            let st = state.lock().unwrap();
            assert_eq!(st.exec_dispatches, 2, "executor must run exactly 2 rounds");
            assert!(
                st.exec_last_prompt.contains("marker.ok"),
                "round 2 prompt must include failed audit item: {}",
                st.exec_last_prompt
            );
            assert_eq!(st.audit_creates, 2, "must spawn 2 fresh audit sessions");
            assert_eq!(
                st.audit_repairs, 1,
                "round 1 non-JSON audit reply must trigger 1 automatic schema repair turn"
            );
            for (no_parent, parent_sid, wf_run) in &st.audit_parent_checks {
                assert!(*no_parent, "audit create must pass no_parent=true");
                assert_eq!(*parent_sid, None, "audit session must have no parent");
                assert_eq!(wf_run.as_deref(), Some(run_id.as_str()));
            }
            for prompt in &st.audit_prompts {
                assert!(
                    prompt.contains("sleep 20 && touch marker.ok"),
                    "auditor must receive objective executor tool trace"
                );
                assert!(
                    !prompt.contains("executor-reply-round-"),
                    "auditor must NEVER receive executor assistant narration"
                );
            }
        }

        // Verify `session read --last-assistant` and `--tools-only --json`.
        let read_out = Command::new(&agent)
            .args(["session", "read", "s-exec-1", "--last-assistant"])
            .env("ANIX_AGENT_SOCKET", &host_sock)
            .output()
            .unwrap();
        assert!(
            read_out.status.success(),
            "session read --last-assistant failed: {}",
            String::from_utf8_lossy(&read_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&read_out.stdout).trim(),
            "executor-reply-round-2"
        );

        let tools_out = Command::new(&agent)
            .args(["session", "read", "s-exec-1", "--tools-only", "--json"])
            .env("ANIX_AGENT_SOCKET", &host_sock)
            .output()
            .unwrap();
        assert!(
            tools_out.status.success(),
            "session read --tools-only --json failed: {}",
            String::from_utf8_lossy(&tools_out.stderr)
        );
        let tools_json: serde_json::Value = serde_json::from_slice(&tools_out.stdout).unwrap();
        assert_eq!(tools_json["session_id"], "s-exec-1");
        assert_eq!(tools_json["tools"][0]["cmd"], "sleep 20 && touch marker.ok");
        assert_eq!(tools_json["tools"][0]["exit_code"], 0);
        assert!(!String::from_utf8_lossy(&tools_out.stdout).contains("executor-reply-round-"));

        // Verify `wf status` prints compact single-line steps (no raw multiline prompt dump).
        let st_out = Command::new(&agent)
            .args(["wf", "status", &run_id])
            .env("ANIX_WF_HOME", &wf_home)
            .output()
            .unwrap();
        assert!(st_out.status.success());
        let st_text = String::from_utf8_lossy(&st_out.stdout);
        assert!(
            !st_text.contains("Objective executor tool trace"),
            "wf status must truncate multiline prompt argv: {st_text}"
        );

        stop.store(true, Ordering::Release);
        let _ = server_handle.join();
        let _ = fs::remove_dir_all(&tmp);
    }
}
