#!/usr/bin/env sh
# --- anix-workflow ---
# name: execute-audit-loop
# description: Deterministic supervisor workflow: milestone gate -> executor dispatch -> durable session wait -> verification -> isolated read-only audit (with objective tool trace & unverifiable triage) -> bounded rework loop -> human sign-off
# on_interrupt: fail
# inputs:
#   executor_session: ""
#   task: ""
#   verify_cmd: "true"
#   max_rounds: "3"
#   audit_profile: "agy"
#   audit_policy: "auto"
#   executor_wait: "12h"
#   node: ""
#   cwd: ""
# ---
#
# Usage:
#   anix-agent wf run examples/workflows/execute-audit-loop.sh \
#     --input executor_session=s-exec-1234 \
#     --input task="Implement feature X and make tests pass" \
#     --input verify_cmd="cargo test --workspace" \
#     --input max_rounds=3 \
#     --input audit_profile=agy \
#     --input executor_wait=12h
#
# Notes:
# - Set `ANIX_AGENT_BIN` to override the `anix-agent` binary path (defaults to `anix-agent`).
# - Set `ANIX_WF_SUSPEND_ASKS=1` to force `--suspend` on `wf ask` gates (useful in non-TTY / CI runs).

set -eu

ANIX="${ANIX_AGENT_BIN:-anix-agent}"
EXEC_SID="${ANIX_INPUT_EXECUTOR_SESSION:-}"
TASK="${ANIX_INPUT_TASK:-}"
VERIFY_CMD="${ANIX_INPUT_VERIFY_CMD:-true}"
MAX_ROUNDS="${ANIX_INPUT_MAX_ROUNDS:-3}"
AUDIT_PROFILE="${ANIX_INPUT_AUDIT_PROFILE:-agy}"
AUDIT_POLICY="${ANIX_INPUT_AUDIT_POLICY:-auto}"
EXEC_WAIT="${ANIX_INPUT_EXECUTOR_WAIT:-12h}"
TARGET_NODE="${ANIX_INPUT_NODE:-}"
WORK_CWD="${ANIX_INPUT_CWD:-$(pwd)}"

if [ -z "$EXEC_SID" ]; then
  echo "error: --input executor_session=<SID> is required" >&2
  exit 2
fi
if [ -z "$TASK" ]; then
  echo "error: --input task=<DESCRIPTION> is required" >&2
  exit 2
fi

ASK_FLAGS=""
if [ "${ANIX_WF_SUSPEND_ASKS:-0}" = "1" ]; then
  ASK_FLAGS="--suspend"
fi

# Persist audit JSON schema inside the run's durable artifacts dir so replays see identical paths.
# Distinguishes confirmed defects (`failed`) from infrastructure/observability gaps (`unverifiable`)
# so the executor is never bounced on items it cannot fix.
SCHEMA_FILE="$ANIX_WF_DIR/audit-schema.json"
cat > "$SCHEMA_FILE" <<'EOF'
{
  "type": "object",
  "required": ["pass", "summary", "failed", "unverifiable"],
  "properties": {
    "pass": { "type": "boolean" },
    "summary": { "type": "string" },
    "failed": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["item", "evidence"],
        "properties": {
          "item": { "type": "string" },
          "evidence": { "type": "string" }
        }
      }
    },
    "unverifiable": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["item", "reason"],
        "properties": {
          "item": { "type": "string" },
          "reason": { "type": "string" }
        }
      }
    }
  }
}
EOF

# 1. Human milestone approval gate before dispatching work.
# shellcheck disable=SC2086
APPROVAL=$("$ANIX" wf ask approve-milestone --approve $ASK_FLAGS \
  "Approve milestone on session $EXEC_SID? Task: $TASK (verify: $VERIFY_CMD)")
if [ "$APPROVAL" != "allow" ]; then
  "$ANIX" wf stop --fail "milestone rejected by human ($APPROVAL)"
  exit 1
fi

# Helpers: parse structured audit JSON without assuming jq is installed.
parse_audit_verdict() {
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$1" | python3 -c '
import sys, json
d = json.load(sys.stdin)
failed = d.get("failed") or []
unver = d.get("unverifiable") or []
passed = (d.get("pass") is True) and len(failed) == 0 and len(unver) == 0
if len(failed) > 0:
    print("fail")
elif len(unver) > 0:
    print("unverifiable")
elif passed:
    print("pass")
else:
    print("fail")
'
  else
    case "$1" in
      *'"pass":true'*|*'"pass": true'*) echo "pass" ;;
      *) echo "fail" ;;
    esac
  fi
}

parse_audit_report() {
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$1" | python3 -c '
import sys, json
d = json.load(sys.stdin)
print(d.get("summary", ""))
failed = d.get("failed") or []
unver = d.get("unverifiable") or []
if failed:
    print("Failed:")
    for f in failed:
        print("- " + str(f.get("item", "?")) + ": " + str(f.get("evidence", "")))
if unver:
    print("Unverifiable (needs human check):")
    for u in unver:
        print("- " + str(u.get("item", "?")) + ": " + str(u.get("reason", "")))
'
  else
    printf '%s\n' "$1"
  fi
}

CURRENT_PROMPT="$TASK"
ROUND=1
ROUNDS_RUN=0
PASSED=0
VERIFY_OK=0
AUDIT_VERDICT="unrun"
LAST_AUDIT_REPORT="(not run)"

while [ "$ROUND" -le "$MAX_ROUNDS" ]; do
  ROUNDS_RUN="$ROUND"

  # 2. Dispatch work to executor session (idempotent message-id prevents duplicate sends on replay).
  if [ -n "$TARGET_NODE" ]; then
    "$ANIX" wf step dispatch -- \
      "$ANIX" session --node "$TARGET_NODE" send \
        --message-id "$ANIX_WF_RUN_ID:exec:$ROUND" \
        "$EXEC_SID" "$CURRENT_PROMPT" >/dev/null
  else
    "$ANIX" wf step dispatch -- \
      "$ANIX" session send \
        --message-id "$ANIX_WF_RUN_ID:exec:$ROUND" \
        "$EXEC_SID" "$CURRENT_PROMPT" >/dev/null
  fi

  # 3. Durable zero-idle wait for executor turn to settle (suspends script process tree while busy).
  if [ -n "$TARGET_NODE" ]; then
    "$ANIX" wf wait exec-turn --session "$EXEC_SID" --node "$TARGET_NODE" --max "$EXEC_WAIT"
  else
    "$ANIX" wf wait exec-turn --session "$EXEC_SID" --max "$EXEC_WAIT"
  fi

  # 4. Run deterministic verification script (`--keep-exit` caches pass/fail observation deterministically).
  VERIFY_OUT=""
  if VERIFY_OUT=$("$ANIX" wf step verify --keep-exit -- sh -c "$VERIFY_CMD"); then
    VERIFY_OK=1
  else
    VERIFY_OK=0
  fi

  # 4b. Collect objective executor tool trace (commands, exit codes, timestamps ONLY —
  #     all assistant narration & reasoning stripped) so process claims can be audited cleanly.
  if [ -n "$TARGET_NODE" ]; then
    EXEC_TOOLS=$("$ANIX" wf step exec-tools -- \
      "$ANIX" session --node "$TARGET_NODE" read "$EXEC_SID" --tail 2 --tools-only --json)
  else
    EXEC_TOOLS=$("$ANIX" wf step exec-tools -- \
      "$ANIX" session read "$EXEC_SID" --tail 2 --tools-only --json)
  fi

  # 5. Launch a FRESH, ISOLATED audit session (`--no-parent`, configurable `--policy`, default `auto`
  #    with explicit read-only prompt instruction so inspection tools like git/wc/od/sqlite3 can run).
  #    Crucially, the auditor sees ONLY the task requirement, workspace files, deterministic
  #    verification output, and raw tool-call traces — NEVER the executor's assistant narration.
  AUDIT_PROMPT="Independent read-only audit (round $ROUND/$MAX_ROUNDS).
Inspect the workspace and evidence directly and verify whether the requirement is genuinely satisfied.
Rules:
- You may run any read-only command to verify; do NOT modify, fix, or create any files — only report your findings.
- Cite concrete file paths, verify output, or tool-trace timestamps/exit codes as evidence.
- Put confirmed defects / unmet requirements in \"failed\".
- If a check cannot be verified due to environment/permission/observability limits, put it in \"unverifiable\" (NOT \"failed\") so it is escalated to the human reviewer instead of bouncing the executor.

Requirement:
$TASK

Deterministic verify_cmd ($VERIFY_CMD) passed=$VERIFY_OK output:
$VERIFY_OUT

Objective executor tool trace (assistant narration stripped):
$EXEC_TOOLS"

  if [ -n "$TARGET_NODE" ]; then
    AUDIT_JSON=$("$ANIX" wf step audit -- \
      "$ANIX" session --node "$TARGET_NODE" create \
        --no-parent \
        --profile "$AUDIT_PROFILE" \
        --policy "$AUDIT_POLICY" \
        --cwd "$WORK_CWD" \
        --title "Audit #$ROUND ($ANIX_WF_RUN_ID)" \
        --message-id "$ANIX_WF_RUN_ID:audit:$ROUND" \
        --output-schema "$SCHEMA_FILE" \
        --print-final \
        "$AUDIT_PROMPT")
  else
    AUDIT_JSON=$("$ANIX" wf step audit -- \
      "$ANIX" session create \
        --no-parent \
        --profile "$AUDIT_PROFILE" \
        --policy "$AUDIT_POLICY" \
        --cwd "$WORK_CWD" \
        --title "Audit #$ROUND ($ANIX_WF_RUN_ID)" \
        --message-id "$ANIX_WF_RUN_ID:audit:$ROUND" \
        --output-schema "$SCHEMA_FILE" \
        --print-final \
        "$AUDIT_PROMPT")
  fi

  AUDIT_VERDICT=$(parse_audit_verdict "$AUDIT_JSON")
  LAST_AUDIT_REPORT=$(parse_audit_report "$AUDIT_JSON")

  if [ "$VERIFY_OK" = "1" ] && [ "$AUDIT_VERDICT" = "pass" ]; then
    PASSED=1
    break
  fi

  # Do NOT bounce the executor when deterministic verification passed and the auditor found
  # zero concrete defects (only unverifiable items needing human triage).
  if [ "$VERIFY_OK" = "1" ] && [ "$AUDIT_VERDICT" = "unverifiable" ]; then
    break
  fi

  # 6. Feed ONLY the failed deterministic checks & audit evidence back to the executor.
  CURRENT_PROMPT="Verification/audit round $ROUND failed (verify_ok=$VERIFY_OK, verdict=$AUDIT_VERDICT).
Fix the following confirmed failures and do not claim completion until every check passes:

$LAST_AUDIT_REPORT

Verification output:
$VERIFY_OUT"

  ROUND=$((ROUND + 1))
done

# 7. Final human sign-off with a single-page summary of verification & audit evidence.
# shellcheck disable=SC2086
DECISION=$("$ANIX" wf ask final-review --choices Accept,Rework,Abort $ASK_FLAGS \
  "Completed $ROUNDS_RUN round(s) (passed=$PASSED, verify_ok=$VERIFY_OK, verdict=$AUDIT_VERDICT). Audit summary: $LAST_AUDIT_REPORT")

case "$DECISION" in
  Accept)
    "$ANIX" wf stop "accepted after round $ROUNDS_RUN"
    ;;
  Rework)
    "$ANIX" wf stop --fail "human requested rework after round $ROUNDS_RUN"
    exit 1
    ;;
  *)
    "$ANIX" wf stop --fail "aborted by human ($DECISION)"
    exit 1
    ;;
esac
