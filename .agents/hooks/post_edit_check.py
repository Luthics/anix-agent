#!/usr/bin/env python3
"""Fast PostToolUse verification loop: runs `bun test` whenever WebUI TS/TSX files are edited."""

import json
import os
import subprocess
import sys

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
WEB_DIR = os.path.join(REPO_ROOT, "crates", "anix-web", "web")


def main() -> None:
    try:
        payload = json.load(sys.stdin)
    except Exception:
        print("{}")
        return

    if payload.get("error"):
        print("{}")
        return

    args = (payload.get("toolCall") or {}).get("args") or {}
    path = str(args.get("Path") or "")
    if not path or not path.endswith((".ts", ".tsx")):
        print("{}")
        return
    if "crates/anix-web/web/" not in path.replace("\\", "/"):
        print("{}")
        return

    try:
        proc = subprocess.run(
            ["bun", "test"],
            cwd=WEB_DIR,
            capture_output=True,
            text=True,
            timeout=15,
        )
    except Exception:
        print("{}")
        return

    if proc.returncode == 0:
        print("{}")
        return

    tail = ((proc.stdout or "") + "\n" + (proc.stderr or "")).strip()[-1800:]
    print(
        json.dumps(
            {
                "overwriteResult": (
                    f"File saved ({os.path.basename(path)}), BUT PostToolUse `bun test` FAILED:\n"
                    f"{tail}\nFix this regression before moving on."
                )
            }
        )
    )


if __name__ == "__main__":
    main()
