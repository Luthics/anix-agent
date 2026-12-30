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
         - Delegated subagents (local or remote Hive node, including restricted worker nodes): use `anix` MCP `delegate` (`workspace`: `direct` default or `worktree`; `policy`: `plan` read-only default, `ask`, or `auto`). When delegating to a remote `node` with write permission (`policy: ask|auto` or writable ACP mode), you MUST pass an explicit `cwd` on the target machine.\n\
         - Reactive ownership (whoever spawns a subagent owns it): delegated subagents automatically wake you up when they finish, ask a clarifying question, or request command approval — after delegating long-running work, end your turn to wait for automatic wakeup instead of polling `wait` in a loop. Answer subagent questions via `send`; review and resolve subagent approval requests via `approve` (or ask the user in your own reply if human judgment is required).\n\
         - Peer-to-peer sessions & Always-On Bots (local or remote): use `anix` MCP `send(id, message, intent=...)` (defaults to `wait_s: 0`, immediate delivery). Bots accept logical IDs `bot:<id>`, `<node>/bot:<id>`, or `bot:<node>/<id>` (auto-discovers across online Hive nodes, cold-wakes dormant bots, and survives session roll-over; check `list_agents` for visible cluster bots). Use `intent=\"request\"` when expecting a reply — the peer will actively call `send(id=reply_to, intent=\"reply\", in_reply_to=message_id, wait_s=0)` when done (normal text written inside the peer's session is NOT forwarded automatically, so never tell a peer to just reply in-session). Use `intent=\"notice\"` for one-way updates (no reply expected) and `intent=\"reply\"` to answer an incoming peer request.\n\
         - First-class Bot CLI: `anix-agent bot send [--node <peer>] [--intent request|notice|reply] [--steer|--queue] [--wait [SECS]] [--json] <bot_id> \"<msg>\"` (local-first + cluster discovery, no `hive exec` needed).\n\
         - Asynchronous non-blocking user question: use `request_user_input_async(title, prompt, choices)` to pop up a persistent `ask_user` card in the user's chat window. It returns `{{\"accepted\": true, \"request_id\": \"...\"}}` immediately without blocking your turn — continue independent work or finish cleanly, and the user's reply will arrive later as an async turn.\n\
         - Lossless memory recall (read-only): use `memory_grep(query, scope?, days?, limit?)` to search `MEMORY.md`, `memory/*.md`, `notes/*.md`, `dag.jsonl`, `goals.json`, `messages.jsonl`, and active/retired `timeline.jsonl` (returns `<= 3 KB` ranked hits); drill into a DAG node or topic outline with `memory_describe(target)` (`<= 2 KB`); read exact verbatim turns from `timeline.jsonl` via `memory_expand(session_id, seq_start, seq_end)` (`<= 8 KB` with `next_seq` cursor).\n\
         - Multi-machine Hive cluster (PQ ACL-enforced CLI): `anix-agent hive status --json`, `anix-agent hive exec <node> -- <cmd>`, `anix-agent hive describe <node> [--json]`, `anix-agent hive call <node> <tool> --args '<json>' [--json]` (IoT/ESP32/Android edge devices), `anix-agent hive notify <node> --title <t> \"<body>\"`, `anix-agent hive inbox`.\n\
         - Local or remote sibling sessions (CLI): `anix-agent session [--node <peer>] list`, `anix-agent session [--node <peer>] read <id> --tail 10`, `anix-agent session [--node <peer>] send [--wait [SECS]] [--json] [--message-id <id>] [--steer] <id> \"<msg>\"` (use `--wait --json --message-id` for idempotent scripted turns, `--steer` to inject mid-turn without cancelling when busy, or `--notify` to report passively), `anix-agent session [--node <peer>] create|wait|cancel`.\n\
         - POSIX durable workflows (CLI, best-effort at-least-once): `anix-agent wf ls|run [--detached]|resume [--from-drift]|status|logs|answer|cancel|gc` using `anix-agent wf step <key> [--keep-exit] [--stdin] -- <argv...>` and `anix-agent wf ask <key> (--approve|--choices a,b|--schema f.json) \"<prompt>\"` (project scripts in `./.anix/workflows/` are manual-run only; never declare inline cron/webhook triggers)."
    )
}

pub(crate) fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_agents",
            "description": "List available coding agents (`codex`, `agy`, `claude`, `dsh`, native `anix`), visible local & cluster-online Always-On Bots (with ready-to-use logical `send` IDs like `bot:<id>` / `<node>/bot:<id>`), and online Hive cluster nodes that accept cross-machine delegation via `delegate(node=...)`.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            }
        },
        {
            "name": "delegate",
            "description": "Start a delegated subagent (`codex`, `agy`, `claude`, `dsh`, or native `anix`) as an independent Anix Workbench daemon session visible in WebUI, CLI, and Hive topology. Delegated sessions run independently and are NOT paused or cancelled by user chat or parent turn handoffs. Where it runs (`workspace`: `direct` default | `worktree`) is orthogonal to permissions (`policy`: `plan` read-only default | `ask` | `auto`). For remote Hive `node` write tasks (`policy: ask|auto`), `cwd` on the target machine is REQUIRED. Waits up to `wait_s` seconds (default 45s) and returns `{id, status, turns, resumable, summary, ...}` (remote IDs are prefixed `<node>:<session_id>`). Continue the same conversation via `send(id, message)`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": {
                        "type": "string",
                        "description": "Target agent backend: `codex`, `agy`, `claude`, `dsh`, or `anix`."
                    },
                    "task": {
                        "type": "string",
                        "description": "Self-contained task instructions (goal, constraints, expected output)."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Target working directory path on the target machine (recommended locally; REQUIRED when delegating to a remote `node` with writable `policy` such as `ask` or `auto`)."
                    },
                    "node": {
                        "type": "string",
                        "description": "Optional remote Hive node ID (from `list_agents`) to run this subagent on another machine."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short title shown in WebUI sidebar tree."
                    },
                    "workspace": {
                        "type": "string",
                        "enum": ["direct", "worktree"],
                        "description": "Where the subagent runs: `direct` (default, directly in `cwd`; works in non-git directories) or `worktree` (isolated git worktree branch; never auto-merged). Orthogonal to `policy`."
                    },
                    "policy": {
                        "type": "string",
                        "description": "What the subagent is allowed to do: `plan` (default, read-only), `ask` (requires approval for writes/commands), `auto` (auto-approve writes/commands), or a backend-native ACP mode ID (e.g. Codex `agent-full-access`, `workspace-write`, `read-only`; Claude `acceptEdits`, `bypassPermissions`). Never inherited automatically — pass explicitly to allow edits, and always pair with an explicit `cwd` when targeting a remote `node`."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional target model ID (e.g. `gpt-6.2-sol`, `claude-opus-5-5`, or `provider/model` for `anix`)."
                    },
                    "effort": {
                        "type": "string",
                        "description": "Optional reasoning effort level (e.g. `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`)."
                    },
                    "context_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional relevant file paths for the subagent to inspect."
                    },
                    "goal_id": {
                        "type": "string",
                        "description": "Optional Bot Goal ID (`g_...`) linked to this delegated subagent (returned in completion wakeups and preserved across Bot session rollovers)."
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
            "description": "Send a message to an Always-On Bot (`bot:<id>`, `<node>/bot:<id>`, or `bot:<node>/<id>`) OR an existing local/remote peer session or delegated subagent (`s-abc123` or `<node>:s-abc123`), preserving conversation history and workspace. Bot logical IDs automatically route across online Hive nodes, enforce Bot permissions/filters, cold-wake dormant bots, and survive session roll-over. For peer sessions/bots, normal in-session output is NOT auto-forwarded back: pass `intent: \"request\"` (default) when expecting an active reply via `send`, `intent: \"notice\"` for one-way updates, or `intent: \"reply\"` with `in_reply_to` when answering an earlier request. Defaults to `wait_s: 0` (returns immediate delivery receipt; do not treat delivery as task completion) and `steer: true` (except `intent: \"reply\"` defaults to `steer: false`). Inspect `delivery` / `queued` / `delivery_note` / `message_id` in the response.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Logical Bot ID (`bot:<id>`, `<node>/bot:<id>`, `bot:<node>/<id>`) OR existing session/subagent ID (`s-...` or `<node>:s-...`)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Instruction, question, notice, or reply body."
                    },
                    "intent": {
                        "type": "string",
                        "enum": ["request", "notice", "reply"],
                        "description": "Message intent: `request` (default when `in_reply_to` omitted; expects peer to reply via `send`), `notice` (one-way, no reply), or `reply` (answers an earlier request, default when `in_reply_to` is set)."
                    },
                    "in_reply_to": {
                        "type": "string",
                        "description": "Original `message_id` from an incoming peer `request` when sending `intent: \"reply\"`."
                    },
                    "steer": {
                        "type": "boolean",
                        "description": "Optional: when true and target is busy, deliver immediately via native lossless mid-turn steering when supported (auto-falls back to queue otherwise); set false to queue behind the active turn. Defaults to `true` for `request`/`notice` and `false` for `reply`."
                    },
                    "wait_s": {
                        "type": "integer",
                        "description": "Max seconds to wait synchronously for a reply (0–120, default 0 for immediate async delivery receipt)."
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
        },
        {
            "name": "request_user_input_async",
            "description": "Ask the human user a non-blocking, persistent question (`delivery: \"async\"`). Pins a durable `ask_user` card right above the user's chat composer (survives turns & restarts) and IMMEDIATELY returns `{\"accepted\": true, \"request_id\": \"...\"}` without blocking your turn. Continue doing other independent work or end your turn normally; whenever the user responds, their reply is delivered back into this session asynchronously (steered if busy, or waking the session if idle).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Short question heading displayed on the persistent ask_user card."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional extra context or detail for the user."
                    },
                    "choices": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional quick-reply choice buttons (the user can also enter custom text)."
                    },
                    "timeout_s": {
                        "type": "integer",
                        "description": "Optional expiry in seconds (omit or 0 for no expiry)."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional target session ID; defaults automatically to the current session."
                    }
                },
                "required": ["title"]
            }
        },
        {
            "name": "memory_grep",
            "description": "Search lossless Bot or session memory (`MEMORY.md`, `HANDOFF.md`, `memory/*.md`, `notes/*.md`, `dag.jsonl`, `goals.json`, `messages.jsonl`, and high-SNR slices of active/retired `timeline.jsonl`) using pure-Rust bilingual BM25-lite ranking with recency decay. Returns at most `<= 3 KB` of ranked snippets (`{source, node_id?, session_id?, seq?, ts, score, snippet}`). Call this BEFORE saying you forgot something or guessing past facts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords, identifier, commit hash, error message, or bilingual phrase to recall."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["all", "memory", "notes", "dag", "goals", "messages", "timeline"],
                        "description": "Optional search scope (default `all`)."
                    },
                    "days": {
                        "type": "integer",
                        "description": "Optional recency window in days (omit for all time)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max hits to return (default 8, max 20)."
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "memory_describe",
            "description": "Inspect a retired-session summary node in `dag.jsonl` (by `node_id` or `\"dag\"` for overview, showing children, seq range, timestamps, and summary) OR inspect the Markdown heading outline and preview of a `memory/<topic>.md` file. Hard-capped at `<= 2 KB`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "A `dag_*` node ID, `\"dag\"`, or a topic filename such as `memory/deploy.md` or `deploy`."
                    }
                },
                "required": ["target"]
            }
        },
        {
            "name": "memory_expand",
            "description": "Losslessly read verbatim turns `[seq_start..=seq_end]` from an authorized active or retired `timeline.jsonl` archive (using `session_id` and `seq` pointers returned by `memory_grep` or `memory_describe`). Hard-capped at `<= 8 KB` per call with a `next_seq` cursor for pagination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Session ID (`s-...`) returned by `memory_grep` or `memory_describe`."
                    },
                    "seq_start": {
                        "type": "integer",
                        "description": "Inclusive starting sequence number."
                    },
                    "seq_end": {
                        "type": "integer",
                        "description": "Inclusive ending sequence number."
                    },
                    "max_chars": {
                        "type": "integer",
                        "description": "Optional character/byte budget (default 8192, max 8192)."
                    }
                },
                "required": ["session_id", "seq_start", "seq_end"]
            }
        }
    ])
}
