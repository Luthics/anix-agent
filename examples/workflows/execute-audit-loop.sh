#!/usr/bin/env sh
# --- anix-workflow ---
# name: execute-audit-loop
# description: Deterministic supervisor workflow: milestone gate -> executor dispatch -> durable session wait -> verification -> isolated read-only audit -> bounded rework loop -> human sign-off
# on_interrupt: fail
# inputs:
#   executor_session: ""
#   task: ""
#   verify_cmd: "true"
#   max_rounds: "3"
#   audit_profile: "agy"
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
SCHEMA_FILE="$ANIX_WF_DIR/audit-schema.json"
cat > "$SCHEMA_FILE" <<'EOF'
{
  "type": "object",
  "required": ["pass", "summary", "failed"],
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

# Helper: extract JSON boolean `pass` ("true"/"false") and human-readable summary/failures
# without assuming jq is installed (uses python3 when available, with pure-POSIX fallback).
parse_audit_pass() {
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$1" | python3 -c 'import sys, json; d = json.load(sys.stdin); print("true" if d.get("pass") is True else "false")'
  else
    case "$1" in
      *'"pass":true'*|*'"pass": true'*) echo "true" ;;
      *) echo "false" ;;
    esac
  fi
}

parse_audit_report() {
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$1" | python3 -c '
import sys, json
d = json.load(sys.stdin)
print(d.get("summary", ""))
for f in d.get("failed", []):
    item = f.get("item", "?")
    ev = f.get("evidence", "")
    print("- " + str(item) + ": " + str(ev))
'
  else
    printf '%s\n' "$1"
  fi
}

CURRENT_PROMPT="$TASK"
ROUND=1
PASSED=0
VERIFY_OK=0
LAST_AUDIT_REPORT="(not run)"

while [ "$ROUND" -le "$MAX_ROUNDS" ]; do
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

  # 5. Launch a FRESH, ISOLATED, READ-ONLY audit session (`--no-parent` + `--policy plan`).
  #    Crucially, the auditor sees ONLY the task requirement, workspace files, and deterministic
  #    verification output — NEVER the executor session's conversation or narrative.
  AUDIT_PROMPT="Independent read-only audit (round $ROUND/$MAX_ROUNDS).
Inspect the workspace directly and verify whether the requirement is genuinely satisfied.
Do NOT trust prior narratives; cite concrete file paths or command outputs as evidence.

Requirement:
$TASK

Deterministic verify_cmd ($VERIFY_CMD) passed=$VERIFY_OK output:
$VERIFY_OUT"

  if [ -n "$TARGET_NODE" ]; then
    AUDIT_JSON=$("$ANIX" wf step audit -- \
      "$ANIX" session --node "$TARGET_NODE" create \
        --no-parent \
        --profile "$AUDIT_PROFILE" \
        --policy plan \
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
        --policy plan \
        --cwd "$WORK_CWD" \
        --title "Audit #$ROUND ($ANIX_WF_RUN_ID)" \
        --message-id "$ANIX_WF_RUN_ID:audit:$ROUND" \
        --output-schema "$SCHEMA_FILE" \
        --print-final \
        "$AUDIT_PROMPT")
  fi

  AUDIT_PASS=$(parse_audit_pass "$AUDIT_JSON")
  LAST_AUDIT_REPORT=$(parse_audit_report "$AUDIT_JSON")

  if [ "$VERIFY_OK" = "1" ] && [ "$AUDIT_PASS" = "true" ]; then
    PASSED=1
    break
  fi

  # 6. Feed ONLY the failed deterministic checks & audit evidence back to the executor.
  CURRENT_PROMPT="Verification/audit round $ROUND failed (verify_ok=$VERIFY_OK, audit_pass=$AUDIT_PASS).
Fix the following items and do not claim completion until every check passes:

$LAST_AUDIT_REPORT

Verification output:
$VERIFY_OUT"

  ROUND=$((ROUND + 1))
done

# 7. Final human sign-off with a single-page summary of verification & audit evidence.
# shellcheck disable=SC2086
DECISION=$("$ANIX" wf ask final-review --choices Accept,Rework,Abort $ASK_FLAGS \
  "Completed $ROUND round(s) (passed=$PASSED, verify_ok=$VERIFY_OK). Audit summary: $LAST_AUDIT_REPORT")

case "$DECISION" in
  Accept)
    "$ANIX" wf stop "accepted after round $ROUND"
    ;;
  Rework)
    "$ANIX" wf stop --fail "human requested rework after round $ROUND"
    exit 1
    ;;
  *)
    "$ANIX" wf stop --fail "aborted by human ($DECISION)"
    exit 1
    ;;
esac
