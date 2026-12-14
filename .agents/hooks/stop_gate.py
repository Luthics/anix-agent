#!/usr/bin/env python3
"""Deterministic Stop gate: blocks turn completion if dirty WebUI/dist/tests are broken."""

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

    # Never loop infinitely or block errors/user cancellations.
    if payload.get("continuationActive"):
        print("{}")
        return
    if payload.get("terminationReason") != "NO_TOOL_CALL":
        print("{}")
        return

    try:
        st = subprocess.run(
            ["git", "status", "--porcelain"],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            timeout=5,
        )
    except Exception:
        print("{}")
        return

    dirty_lines = [l for l in st.stdout.splitlines() if l.strip()]
    web_src_dirty = any("crates/anix-web/web/src/" in l for l in dirty_lines)
    web_dist_dirty = any("crates/anix-web/web/dist/" in l for l in dirty_lines)
    if not web_src_dirty:
        print("{}")
        return

    # 1. Check dist freshness when web/src changed.
    if not web_dist_dirty:
        dist_index = os.path.join(WEB_DIR, "dist", "index.html")
        src_root = os.path.join(WEB_DIR, "src")
        dist_mtime = os.path.getmtime(dist_index) if os.path.exists(dist_index) else 0.0
        stale = False
        for dp, _, fns in os.walk(src_root):
            for fn in fns:
                if os.path.getmtime(os.path.join(dp, fn)) > dist_mtime:
                    stale = True
                    break
            if stale:
                break
        if stale:
            print(
                json.dumps(
                    {
                        "decision": "continue",
                        "reason": "WebUI source under crates/anix-web/web/src changed, but crates/anix-web/web/dist/ is stale. Run `(cd crates/anix-web/web && bun test && bun run build)` before finishing.",
                    }
                )
            )
            return

    # 2. Run fast bun test verification.
    try:
        proc = subprocess.run(
            ["bun", "test"],
            cwd=WEB_DIR,
            capture_output=True,
            text=True,
            timeout=15,
        )
        if proc.returncode != 0:
            tail = ((proc.stdout or "") + "\n" + (proc.stderr or "")).strip()[-1200:]
            print(
                json.dumps(
                    {
                        "decision": "continue",
                        "reason": f"WebUI `bun test` is failing:\n{tail}\nFix failing tests before finishing.",
                    }
                )
            )
            return
    except Exception:
        pass

    print("{}")


if __name__ == "__main__":
    main()
