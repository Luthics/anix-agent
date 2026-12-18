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
}
