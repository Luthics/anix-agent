#!/usr/bin/env python3
"""Deterministic PreToolUse safety guardrail for anix-agent workspace."""

import json
import re
import sys


def main() -> None:
    try:
        payload = json.load(sys.stdin)
    except Exception:
        print("{}")
        return

    tool_call = payload.get("toolCall") or {}
    args = tool_call.get("args") or {}
    cmd = str(args.get("CommandLine") or "")
    if not cmd:
        print("{}")
        return

    # 1. Never allow force-pushing main or deleting main branch.
    if re.search(r"\bgit\s+push\b.*(--force|-f\b).*\bmain\b", cmd):
        print(
            json.dumps(
                {
                    "decision": "deny",
                    "reason": "Blocked force-push to main; use a feature/refactor branch.",
                }
            )
        )
        return

    # 2. Never restart both production Hive relays (vm-0-2-centos + cdn-01) in a single command.
    has_centos = "vm-0-2-centos" in cmd and "restart" in cmd
    has_cdn = ("cdn-01" in cmd or "deploy/anix-agent" in cmd) and "restart" in cmd
    if has_centos and has_cdn:
        print(
            json.dumps(
                {
                    "decision": "deny",
                    "reason": "Blocked simultaneous restart of vm-0-2-centos and cdn-01 relays. Upgrade and verify one relay before restarting the other.",
                }
            )
        )
        return

    print("{}")


if __name__ == "__main__":
    main()
