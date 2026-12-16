//! Static MCP tool schema definitions and host instructions for the `anix` orchestrator server.

use serde_json::{Value, json};

pub(crate) fn build_mcp_instructions() -> String {
    let sid_hint = std::env::var("ANIX_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (current session: `{s}`)"))
        .unwrap_or_default();
    format!(
        "Running inside Anix Workbench (`anix-agent`){sid_hint}:\n\
         - Delegated subagents (local or remote Hive node): use `anix` MCP tools (`list_agents`, `delegate`, `send`, `wait`, `approve`, `cancel`). Delegated agents run as first-class Workbench sessions visible in WebUI/Hive; pass `cwd` explicitly when working in a specific repo, and optional `node` for cross-machine delegation.\n\
         - Reactive ownership (whoever spawns a subagent owns it): delegated subagents automatically wake you up when they finish, ask a clarifying question, or request command approval — after delegating long-running work, end your turn to wait for automatic wakeup instead of polling `wait` in a loop. Answer subagent questions via `send`; review and resolve subagent approval requests via `approve` (or ask the user in your own reply if human judgment is required).\n\
         - Multi-machine Hive cluster (PQ ACL-enforced CLI): `anix-agent hive status --json`, `anix-agent hive exec <node> -- <cmd>`, `anix-agent hive notify <node> --title <t> \"<body>\"`, `anix-agent hive inbox`.\n\
         - Local or remote sibling sessions (CLI): `anix-agent session [--node <peer>] list`, `anix-agent session [--node <peer>] read <id> --tail 10`, `anix-agent session [--node <peer>] send [--steer] <id> \"<msg>\"` (use `--steer` to inject mid-turn without cancelling when busy, or `--notify` to report passively), `anix-agent session [--node <peer>] create|wait|cancel`."
    )
}

pub(crate) fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_agents",
            "description": "List available coding agents (`codex`, `agy`, `claude`, `gemini`, native `anix`) and online Hive cluster nodes that accept cross-machine delegation via `delegate(node=...)`.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            }
        },
        {
            "name": "delegate",
            "description": "Start a delegated subagent (`codex`, `agy`, `claude`, `gemini`, or native `anix`) as an independent Anix Workbench daemon session visible in WebUI, CLI, and Hive topology. Delegated sessions run independently and are NOT paused or cancelled by user chat or parent turn handoffs. Supports local or remote Hive `node`. Waits up to `wait_s` seconds (default 45s) and returns `{id, status, turns, resumable, summary, ...}` (remote IDs are prefixed `<node>:<session_id>`). Continue the same conversation via `send(id, message)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": {
                        "type": "string",
                        "description": "Target agent backend: `codex`, `agy`, `claude`, `gemini`, or `anix`."
                    },
                    "task": {
                        "type": "string",
                        "description": "Self-contained task instructions (goal, constraints, expected output)."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Target working directory path (recommended: pass the repository/project root explicitly)."
                    },
                    "node": {
                        "type": "string",
                        "description": "Optional remote Hive node ID (from `list_agents`) to run this subagent on another machine."
                    },
                    "parent_session_id": {
                        "type": "string",
                        "description": "Optional parent Workbench session ID (auto-inferred when omitted)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short title shown in WebUI sidebar tree."
                    },
                    "workspace": {
                        "type": "string",
                        "enum": ["readonly", "worktree"],
                        "description": "`readonly` (default, safe inspection) or `worktree` (isolated git worktree branch; never auto-merged)."
                    },
                    "policy": {
                        "type": "string",
                        "description": "Optional permission policy (`auto`, `ask`, `plan`) or backend-native ACP mode ID (e.g. Codex `agent-full-access`, `workspace-write`, `agent`, `read-only`; Claude `acceptEdits`, `bypassPermissions`). When omitted: `readonly` defaults to `plan`; `worktree` inherits the parent session's policy (or target node default_mode)."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional target model ID (e.g. `gpt-6.2-sol`, `claude-opus-5-5`, or `provider/model` for `anix`)."
                    },
                    "effort": {
                        "type": "string",
                        "description": "Optional reasoning effort level (e.g. `low`, `medium`, `high`, `xhigh`, `max`)."
                    },
                    "context_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional relevant file paths for the subagent to inspect."
                    },
                    "wait_s": {
                        "type": "integer",
                        "description": "Max seconds to wait synchronously before returning a handle (default 45, max 120)."
                    }
                },
                "required": ["profile", "task"]
            }
        },
        {
            "name": "send",
            "description": "Send a follow-up message to an existing session or delegated subagent (`id`, e.g. `s-abc123` or `luthics-yii:s-abc123`), resuming its exact conversation history and workspace. Defaults to `steer: true`: when the target is busy and supports native lossless mid-turn steering (`agy`, `codex`, `claude`), delivers immediately without cancelling the active turn; otherwise safely queues for the next turn (pass `steer: false` to defer until the current turn ends). Inspect `delivery` / `queued` / `delivery_note` in the response. Waits up to `wait_s` seconds (default 45s).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Existing session or subagent ID (local `s-...` or remote `<node>:s-...`)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Follow-up instruction or question for the subagent."
                    },
                    "steer": {
                        "type": "boolean",
                        "description": "Optional: when true (default) and the target is busy, deliver immediately via native lossless mid-turn steering when supported (auto-falls back to queue otherwise); set false to queue behind the active turn."
                    },
                    "wait_s": {
                        "type": "integer",
                        "description": "Max seconds to wait synchronously before returning a handle (default 45, max 120)."
                    }
                },
                "required": ["id", "message"]
            }
        },
        {
            "name": "wait",
            "description": "Wait for one or more delegated Anix subagents to finish (supports both local `s-...` and remote `<node>:s-...` IDs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Subagent IDs returned by `delegate` (omit or pass [] to wait on any active delegated session)."
                    },
                    "timeout_s": {
                        "type": "integer",
                        "description": "Max seconds to wait (default 45, max 120)."
                    }
                },
                "required": []
            }
        },
        {
            "name": "approve",
            "description": "Resolve a pending command/tool approval requested by a delegated Anix subagent (`id`, local `s-...` or remote `<node>:s-...`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Subagent ID returned by `delegate` (local `s-...` or remote `<node>:s-...`)."
                    },
                    "approval_id": {
                        "type": "string",
                        "description": "Exact `approval_id` from the subagent approval wakeup or `wait` snapshot."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["allow_once", "allow_always_session", "allow_always_persistent", "deny", "abort"],
                        "description": "Decision for the pending approval."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional reason when denying or aborting."
                    }
                },
                "required": ["id", "approval_id", "action"]
            }
        },
        {
            "name": "cancel",
            "description": "Cancel/interrupt a running delegated Anix subagent by ID (local `s-...` or remote `<node>:s-...`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Subagent ID returned by `delegate`."
                    }
                },
                "required": ["id"]
            }
        }
    ])
}
