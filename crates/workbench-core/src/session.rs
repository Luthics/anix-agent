//! XDG session storage, `meta.json` persistence, built-in default `*.agent` materialization,
//! agent discovery (`~/.config/anix/agents/`), and Layer 1 `anix` binary lookup.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use workbench_proto::{ApprovalPolicy, RemoteChildRef};

const BUILTIN_DEFAULT_AGENT: &str = "\
#!/usr/bin/env anix
---
name: anix-agent
shell: msh
output: reply
stderr: auto
---
You are an expert POSIX systems and software engineering agent running inside the interactive `anix-agent` workbench.
Be concise, accurate, and pragmatic. Inspect before editing, verify changes with real commands/tests, and summarize results clearly in Markdown.

Workbench capabilities:
- Your `shell` tool runs through the user's approval policy (`ask`/`auto`/`plan`); if a command is denied or edited, respect the user's feedback and never bypass approval.
- Built-in CLI helpers on `$PATH`: `asub \"<prompt>\"` (fresh sub-agent, add `--fork` to inherit context or `--async` for background `$ANIX_INBOX` wakeup; supports `& wait` parallelism); `anix-agent acp list` & `anix-agent acp run --profile <agy|codex|claude> [--workspace direct|worktree] [--policy plan|ask|auto] [--model <id>] \"<task>\"` to delegate to heterogeneous external ACP agents; `anix-agent hive status --json`, `anix-agent hive exec <node> -- <cmd>`, `anix-agent hive describe <node>`, `anix-agent hive call <node> <tool> --args '<json>'`, `anix-agent hive notify <node> --title <t> \"<body>\"`, `anix-agent session [--node <peer>] list|read|send [--wait] [--json] [--message-id <id>]`, and `anix-agent wf ls|run|resume|status|step|ask` for POSIX durable workflows across sessions, Hive servers, and IoT/edge devices; `aview <image|pdf>` to visually inspect local images/PDFs; `aplan` (`aplan <<'EOF'\n- [x] ...\n- [~] ...\n- [ ] ...\nEOF`, or `aplan clear`) to update the live TUI progress checklist without bloating history; `aclr -t <turn_id> \"<summary>\"` to fold dead-end exploration without breaking prompt cache (see `<runtime_tips>` for full recipes).
";

const BUILTIN_HOW_TO_WORKFLOW_TIP: &str = "\
<!-- anix-agent-builtin-tip:v1 -->
# How to Build POSIX Durable Workflows (`anix-agent wf`)

Anix workflows are ordinary executable scripts (`sh`/`bash`/`python3`/`bun`) wrapped in a private (`0600`) step journal (`steps.jsonl`). Semantics are **best-effort durable, at-least-once**.

## 1. Script Layout (`./.anix/workflows/` or `~/.config/anix/workflows/`)
Use comment-fenced metadata (project scripts are **manual-run only** — never declare inline cron/webhook triggers):

```sh
#!/usr/bin/env bash
# --- anix-workflow ---
# name: goal-fix-and-signal
# description: Verify loop on remote Hive node + ESP32 indicator + human approval gate
# interpreter: bash
# inputs:
#   node: { type: string, default: \"luthics-yii\" }
#   esp:  { type: string, default: \"esp32-s3\" }
# ---
set -euo pipefail

anix-agent wf step led-busy -- anix-agent hive call \"$ANIX_INPUT_ESP\" rgb_led --args '{\"r\":0,\"g\":120,\"b\":255}'
sid=$(anix-agent wf step init -- anix-agent session create --node \"$ANIX_INPUT_NODE\" --profile codex --workspace worktree --policy auto --json \"Prepare workspace\" | jq -r .id)

until anix-agent wf step verify --keep-exit -- anix-agent hive exec \"$ANIX_INPUT_NODE\" -- cargo test; do
  anix-agent wf step fix -- anix-agent session send --wait --json --message-id \"$ANIX_WF_STEP_KEY\" \"$sid\" \"Fix failing tests\"
done

choice=$(anix-agent wf ask ship --choices Ship,Hold \"Tests green — ship release?\")
[ \"$choice\" = \"Ship\" ] || anix-agent wf stop \"held by human\"
anix-agent wf step led-ok -- anix-agent hive call \"$ANIX_INPUT_ESP\" rgb_led --args '{\"r\":0,\"g\":255,\"b\":80}'
```

## 2. Core Primitives & Rules
- `anix-agent wf step <key> [--keep-exit] [--stdin] [--retry N] [--timeout SEC] [--no-cache-output] -- <argv...>`:
  - Direct `exec(argv)` (no implicit shell); stdin defaults to `/dev/null` unless `--stdin` is passed.
  - Keyed by `(key, per_key_ordinal)` (e.g. `verify#1`, `verify#2`): loops work automatically, distinct parallel `& wait` keys never collide, concurrent duplicate keys fail fast.
  - Capture volatile values (`date`, `git rev-parse HEAD`, UUIDs) inside `wf step` — replay drift fails fast (`drift_detected`) unless resumed explicitly with `anix-agent wf resume <run_id> --from-drift [--dry-run] [--yes]`.
  - Nested `wf step`/`wf ask` inside an active step (`$ANIX_WF_STEP_KEY` set) is forbidden.
- `anix-agent wf ask <key> (--approve | --choices a,b | --schema file.json) [--assurance signed|session|any] \"<prompt>\"`:
  - Prompts on interactive TTY or suspends the script process tree cleanly (exit 75); answer via `anix-agent wf answer <run_id> <value> --resume` or WebUI `/workflows`. `assurance=signed` enforces P-256 Android HITL receipt.
- `anix-agent wf wait <key> (--for 30m | --until 2026-12-19T09:00:00Z)`:
  - Short waits (`<=60s`) run inline; longer waits suspend the process tree cleanly and wake automatically via the daemon supervisor.
- `anix-agent session send --wait --json --message-id \"$ANIX_WF_STEP_KEY\" [--output-schema schema.json] <sid> \"...\"` and `anix-agent session fork <sid> --leaf <N>` for structured agent steps & clean WAL branch retries.
- Centralized triggers (`~/.config/anix/workflows.toml`, LocalAdmin CLI only — never inside agent sessions):
  - `anix-agent wf enable <workflow> --schedule \"0 9 * * 1-5\" --webhook <slug> --hive-allow node:esp32-door --max-policy ask`
  - Remote Hive triggers address `cap://wf.<node>` with JSON `{name, inputs, idempotency_key}`; untrusted inputs are isolated in `$ANIX_WF_INPUT_FILE` and sessions are clamped to `max_policy`.
- `anix-agent wf run [--detached] <name-or-path>` / `wf status <id>` / `wf logs <id>` / `wf triggers` / `wf cancel <id>` / `wf gc`.
";

/// Persistent metadata stored per interactive session (`meta.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub created_at: String,
    pub updated_at: String,
    pub agent_path: PathBuf,
    pub model: Option<String>,
    pub provider: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    /// Backend-native ACP permission/execution mode ID (e.g. `agent-full-access`, `acceptEdits`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_mode: Option<String>,
    /// External import origin (`"agy"` / `"claude"` / `"codex"`) for static `/import` WAL copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_source: Option<String>,
    /// Original external session ID recorded on static `/import` to prevent duplicate imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_session_id: Option<String>,
    /// Last authoritative active-context token count observed for this session (especially ACP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_tokens: Option<u64>,
    /// Last authoritative context window capacity observed for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_max_tokens: Option<u32>,
    /// Monotonic counter incremented each time the main worker finishes a reply cycle.
    /// Bounded O(1) per session inside `meta.json` (zero unbounded growth).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub reply_seq: u64,
    /// Monotonic counter incremented on every terminal non-compact, non-SIGINT cycle end
    /// (including errors with zero assistant text) so parent pull-watchers deduplicate reliably
    /// across restarts without missing error completions.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub completion_seq: u64,
    /// Last `reply_seq` acknowledged as read by any connected client (WebUI / TUI).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub read_seq: u64,
    /// Explicit user "Mark as unread" flag (cleared on `mark_session_read` or next human prompt).
    #[serde(default, skip_serializing_if = "is_false")]
    pub manually_unread: bool,
    /// Bounded (~140-char) plain-text snippet of the latest assistant reply (O(1) storage in `meta.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_preview: Option<String>,
    /// Parent Workbench session ID when this session was delegated as a child subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Hive node ID hosting the parent session when delegated across machines (`None` = local).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node: Option<String>,
    /// Originator label (e.g. `"mcp:anix"` or `"cli:session"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_by: Option<String>,
    /// Workspace mode for delegated child sessions (`"direct"` or `"worktree"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<String>,
    /// Git branch created when `workspace_mode == "worktree"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    /// Parent git repository root used to safely clean up a managed worktree on session delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_repo_root: Option<PathBuf>,
    /// Optional workflow run ID that created or drives this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<String>,
    /// Optional workflow step key that created or last drove this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_step_key: Option<String>,
    /// Remote delegated child subagents owned by this parent session (watched via Admin->Worker pull).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_children: Vec<RemoteChildRef>,
    /// Live UI (`:::ui`) protocol spec version already injected into this root human session (`0` = none/disabled).
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub visual_ui_spec_version: u8,
    /// Unified map of incrementally injected session contexts (`context_id -> version/hash`),
    /// covering `core:anix-platform`, `core:visual-ui`, `plugin:<id>`, and `skill:<name>`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub injected_contexts: std::collections::BTreeMap<String, String>,
    pub active_wal: PathBuf,
    pub active_leaf: Option<u64>,
    pub approval_policy: ApprovalPolicy,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl SessionMeta {
    /// Returns `true` when this session was spawned programmatically by another agent or
    /// workflow rather than directly by a human (cleared when detached into a standalone session).
    pub fn is_automated_subsession(&self) -> bool {
        self.parent_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .delegated_by
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    /// Returns `true` when the main worker has produced an unacknowledged reply or the user
    /// explicitly marked this session as unread.
    pub fn has_unread(&self) -> bool {
        self.manually_unread || self.reply_seq > self.read_seq
    }
}

/// Maximum Unicode scalar characters stored in `SessionMeta::last_preview`.
pub const MAX_REPLY_PREVIEW_CHARS: usize = 140;

/// Replace Markdown links `[label](url)` and images `![alt](url)` with their visible `label`/`alt`.
fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_br) = rest.find('[') {
        let is_img = open_br > 0 && rest.as_bytes()[open_br - 1] == b'!';
        let prefix_end = if is_img { open_br - 1 } else { open_br };
        out.push_str(&rest[..prefix_end]);
        let after_open = &rest[open_br + 1..];
        let Some(close_br) = after_open.find(']') else {
            out.push_str(&rest[prefix_end..]);
            return out;
        };
        let label = &after_open[..close_br];
        let after_br = &after_open[close_br + 1..];
        if let Some(after_paren) = after_br.strip_prefix('(') {
            // Find matching closing `)` (allowing simple balanced parens in URLs).
            let mut depth = 1usize;
            let mut close_paren = None;
            for (idx, ch) in after_paren.char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close_paren = Some(idx);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(cp) = close_paren {
                if !label.trim().is_empty() {
                    out.push_str(label.trim());
                }
                rest = &after_paren[cp + 1..];
                continue;
            }
        }
        // Not a valid `[label](url)` link: keep original `[` and advance.
        if is_img {
            out.push('!');
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn is_markdown_rule_or_table_sep(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) && trimmed.len() >= 3 {
        return true;
    }
    if trimmed.contains('|')
        && trimmed
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
    {
        return true;
    }
    false
}

fn strip_list_marker(s: &str) -> &str {
    if let Some(rest) = s
        .strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .or_else(|| s.strip_prefix("• "))
    {
        return rest.trim_start();
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i < bytes.len() && matches!(bytes[i], b'.' | b')') {
        let after = &s[i + 1..];
        if after.starts_with(' ') || after.starts_with('\t') {
            return after.trim_start();
        }
    }
    s
}

/// Compress raw assistant markdown/text into a clean, single-line bounded preview (`<= 140` chars)
/// suitable for Priority Triage cards without inflating `meta.json` or doing WAL scans on list.
pub fn summarize_reply_preview(raw: &str) -> Option<String> {
    let mut prose_parts: Vec<String> = Vec::new();
    let mut table_parts: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut in_fence = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || is_markdown_rule_or_table_sep(trimmed) {
            continue;
        }
        // Handle Markdown table rows separately so prose isn't polluted by `| col | col |`.
        if trimmed.starts_with('|') && trimmed.matches('|').count() >= 2 {
            if table_parts.len() < 3 {
                let cells: Vec<String> = trimmed
                    .trim_matches('|')
                    .split('|')
                    .map(|c| {
                        let c = strip_markdown_links(c.trim());
                        c.replace("**", "")
                            .replace("__", "")
                            .replace("~~", "")
                            .replace('`', "")
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|c| !c.is_empty())
                    .collect();
                if !cells.is_empty() {
                    table_parts.push(cells.join(" · "));
                }
            }
            continue;
        }
        // Strip common leading markdown block markers (`#`, `>`, `- `, `* `, `1. `).
        let s = trimmed.trim_start_matches(['#', '>', ' ', '\t']);
        let s = strip_list_marker(s);
        let unlinked = strip_markdown_links(s);
        let cleaned = unlinked
            .replace("**", "")
            .replace("__", "")
            .replace("~~", "")
            .replace('`', "");
        let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        total_chars += collapsed.chars().count() + 1;
        prose_parts.push(collapsed);
        if total_chars > MAX_REPLY_PREVIEW_CHARS + 16 {
            break;
        }
    }

    let parts = if !prose_parts.is_empty() {
        prose_parts
    } else {
        table_parts
    };
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" ");
    let char_count = joined.chars().count();
    if char_count <= MAX_REPLY_PREVIEW_CHARS {
        Some(joined)
    } else {
        let truncated: String = joined.chars().take(MAX_REPLY_PREVIEW_CHARS - 1).collect();
        Some(format!("{}…", truncated.trim_end()))
    }
}

/// Fast O(1) bounded tail reader for `timeline.jsonl` used to lazily backfill `last_preview`
/// once for pre-v0.0.16 persisted sessions without loading full multi-megabyte journals.
fn extract_last_preview_from_timeline_journal(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const MAX_TAIL_BYTES: u64 = 64 * 1024;

    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);

    // Reconstruct the latest AssistantMessage text from the tail patch stream.
    let mut assistant_texts: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut assistant_order: Vec<String> = Vec::new();
    let mut lines = text.lines();
    if start > 0 {
        // Discard possibly partial first line when seeking into the middle of the file.
        let _ = lines.next();
    }
    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(patch) = serde_json::from_str::<workbench_proto::timeline::TimelinePatch>(trimmed)
        else {
            continue;
        };
        match patch {
            workbench_proto::timeline::TimelinePatch::Append { item } => {
                if let workbench_proto::timeline::TimelineItemKind::AssistantMessage {
                    text, ..
                } = item.kind
                {
                    if !assistant_texts.contains_key(&item.id) {
                        assistant_order.push(item.id.clone());
                    }
                    assistant_texts.insert(item.id, text);
                }
            }
            workbench_proto::timeline::TimelinePatch::AppendDelta {
                id,
                field: workbench_proto::timeline::DeltaField::AssistantText,
                delta,
                ..
            } => {
                if let Some(buf) = assistant_texts.get_mut(&id) {
                    buf.push_str(&delta);
                }
            }
            workbench_proto::timeline::TimelinePatch::Reset { items, .. } => {
                assistant_texts.clear();
                assistant_order.clear();
                for item in items {
                    if let workbench_proto::timeline::TimelineItemKind::AssistantMessage {
                        text,
                        ..
                    } = item.kind
                    {
                        assistant_order.push(item.id.clone());
                        assistant_texts.insert(item.id, text);
                    }
                }
            }
            _ => {}
        }
    }

    assistant_order.into_iter().rev().find_map(|id| {
        assistant_texts
            .get(&id)
            .and_then(|t| summarize_reply_preview(t))
    })
}

/// Lightweight provider descriptor returned by `anix models --json` (zero API keys or config parsing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredProvider {
    pub name: String,
    pub bin: Option<String>,
    pub models: Vec<String>,
}

impl ConfiguredProvider {
    /// Infer wire dialect (`anthropic` | `openai-responses` | `openai-compat`) from `bin` or `name`.
    pub fn inferred_dialect(&self) -> Option<&'static str> {
        for raw in [self.bin.as_deref(), Some(self.name.as_str())]
            .into_iter()
            .flatten()
        {
            let hint = raw.to_ascii_lowercase();
            if hint.contains("anthropic") {
                return Some("anthropic");
            }
            if hint.contains("responses") {
                return Some("openai-responses");
            }
            if hint.contains("compat") {
                return Some("openai-compat");
            }
        }
        None
    }
}

/// Strip redundant trailing path separators (`/` or `\`) while preserving filesystem roots
/// (`"/"`, `"C:\\"`, `"\\\\server\\share\\"`). Prevents `/Users/wenl` and `/Users/wenl/`
/// (or `D:\luthics` and `D:\luthics\`) from splitting into duplicate sidebar projects.
pub fn normalize_cwd_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let normalized = normalize_cwd_str(&raw);
    PathBuf::from(normalized)
}

/// Normalize a workspace path string by stripping redundant trailing slashes/backslashes.
pub fn normalize_cwd_str(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 1 && (bytes[end - 1] == b'/' || bytes[end - 1] == b'\\') {
        // Preserve Windows drive root `C:\` or `C:/`.
        if end == 3 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            break;
        }
        // Preserve UNC share root `\\server\share` (only trim beyond root).
        end -= 1;
    }
    s[..end].to_owned()
}

/// Format canonical `provider/model` display & config key (avoiding double-prefixing).
pub fn format_provider_model(provider: Option<&str>, model: &str) -> String {
    let m = model.trim();
    let Some(p) = provider
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-")
    else {
        return m.to_owned();
    };
    if m.is_empty() || m == "default" {
        return m.to_owned();
    }
    let prefix = format!("{p}/");
    if m.len() > prefix.len()
        && m.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    {
        format!("{p}/{}", &m[prefix.len()..])
    } else {
        format!("{p}/{m}")
    }
}

/// Parse a user-entered `provider/model` (or bare `model`) specifier into `(provider, model)`.
///
/// Recognizes all providers configured in `~/.config/anix/config.toml`, the active provider,
/// and built-in dialect names while preserving embedded slashes in model IDs such as
/// `openrouter/anthropic/claude-opus-4-6` or bare `deepseek-ai/DeepSeek-V3`.
pub fn parse_provider_model_spec(
    raw: &str,
    configured: &[ConfiguredProvider],
    active_provider: Option<&str>,
) -> (Option<String>, String) {
    parse_provider_model_spec_with_cache(raw, configured, None, active_provider)
}

/// Like [`parse_provider_model_spec`], also consulting cached `/models` catalogs when routing
/// a bare model ID to its configured provider.
pub fn parse_provider_model_spec_with_cache(
    raw: &str,
    configured: &[ConfiguredProvider],
    models_cache: Option<&crate::models::ModelsCacheFile>,
    active_provider: Option<&str>,
) -> (Option<String>, String) {
    let trimmed = raw.trim();
    let active_clean = active_provider
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-")
        .map(ToOwned::to_owned);

    if let Some((head, tail)) = trimmed.split_once('/') {
        let head = head.trim();
        let tail = tail.trim();
        if !head.is_empty() && !tail.is_empty() {
            if let Some(cp) = configured
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(head))
            {
                return (Some(cp.name.clone()), tail.to_owned());
            }
            if let Some(ref act) = active_clean
                && act.eq_ignore_ascii_case(head)
            {
                return (Some(act.clone()), tail.to_owned());
            }
            let head_lower = head.to_ascii_lowercase();
            if matches!(
                head_lower.as_str(),
                "openai-responses" | "openai-compat" | "anthropic"
            ) && !tail.contains('/')
            {
                return (Some(head_lower), tail.to_owned());
            }
        }
    }

    let provider_has_model = |p: &ConfiguredProvider| -> bool {
        p.models.iter().any(|m| m == trimmed)
            || models_cache.is_some_and(|c| c.find_model(Some(&p.name), trimmed).is_some())
    };

    // Bare model ID: if active provider lists it, stay on active; else if uniquely listed under
    // one configured provider, auto-route to that provider!
    if let Some(ref act) = active_clean
        && configured
            .iter()
            .any(|p| p.name == *act && provider_has_model(p))
    {
        return (Some(act.clone()), trimmed.to_owned());
    }
    let owners: Vec<&ConfiguredProvider> = configured
        .iter()
        .filter(|p| provider_has_model(p))
        .collect();
    if owners.len() == 1 {
        return (Some(owners[0].name.clone()), trimmed.to_owned());
    }

    (active_clean, trimmed.to_owned())
}

/// Discovered custom slash command (`commands/*.md`) or skill (`skills/*/SKILL.md`) surfaced in `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomSlashKind {
    Command(PathBuf),
    Skill(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomSlashEntry {
    /// Slash command name including leading `/` (e.g. `/review-pr` or `/playwright-cli`).
    pub slash_name: String,
    pub description: String,
    /// Origin badge shown in completion menu (`user`, `project`, or `skill`).
    pub source_tag: &'static str,
    pub kind: CustomSlashKind,
}

/// Persistent cross-session prompt history entry (`~/.local/share/anix-agent/history.jsonl`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub ts: String,
    pub cwd: String,
    pub text: String,
}

/// Summary row shown in `/resume` and `/sessions`.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub meta: SessionMeta,
    pub session_dir: PathBuf,
    pub wal_bytes: u64,
    pub turn_count: usize,
    pub project_label: String,
    pub is_current_project: bool,
}

/// Manages shared Anix session storage (`${XDG_DATA_HOME:-~/.local/share}/anix/sessions/`)
/// and local runtime data (`${XDG_DATA_HOME:-~/.local/share}/anix-agent/`).
#[derive(Debug, Clone)]
pub struct SessionStore {
    pub home_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub config_agents_dir: PathBuf,
    pub cwd: PathBuf,
    pub project_slug: String,
}

impl SessionStore {
    pub fn open(cwd: &Path) -> io::Result<Self> {
        let home_dir = crate::platform::discover_home_dir()
            .ok_or_else(|| io::Error::other("home directory environment variable is not set"))?;

        let xdg_data_root = env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".local").join("share"));

        let sessions_dir = xdg_data_root.join("anix/sessions");
        let data_dir = xdg_data_root.join("anix-agent");

        let runtime_dir = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir).join("anix-agent"),
            None => crate::platform::default_runtime_dir(),
        };

        let config_agents_dir = env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".config"))
            .join("anix/agents");

        ensure_dir_0700(&sessions_dir)?;
        ensure_dir_0700(&data_dir)?;
        ensure_dir_0700(&runtime_dir)?;

        let canonical_cwd = normalize_cwd_path(&crate::platform::canonicalize_display(cwd));
        let project_slug = compute_project_slug(&canonical_cwd);

        Ok(Self {
            home_dir,
            sessions_dir,
            data_dir,
            runtime_dir,
            config_agents_dir,
            cwd: canonical_cwd,
            project_slug,
        })
    }

    pub fn project_sessions_dir(&self) -> PathBuf {
        self.sessions_dir.join(&self.project_slug)
    }

    /// Ensure the built-in v0.4.0 default `*.agent` script exists and return its path.
    pub fn ensure_default_agent(&self) -> io::Result<PathBuf> {
        let dest = self.data_dir.join("default.agent");
        let needs_write = fs::read_to_string(&dest)
            .map(|existing| existing != BUILTIN_DEFAULT_AGENT)
            .unwrap_or(true);
        if needs_write {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            let mut f = crate::platform::open_exec_file(&mut opts, &dest)?;
            f.write_all(BUILTIN_DEFAULT_AGENT.as_bytes())?;
            f.flush()?;
        }
        // Best-effort install `how-to-workflow.md` into `<config>/tips/` for `30-tips` discovery
        // without overwriting any user-customized file.
        if let Some(config_anix) = self.config_agents_dir.parent() {
            let tip_path = config_anix.join("tips").join("how-to-workflow.md");
            let should_write_tip = match fs::read_to_string(&tip_path) {
                Err(_) => true,
                Ok(existing) => {
                    existing.starts_with("<!-- anix-agent-builtin-tip:")
                        && existing != BUILTIN_HOW_TO_WORKFLOW_TIP
                }
            };
            if should_write_tip {
                let _ = workbench_proto::write_file_atomic_0600(
                    &tip_path,
                    BUILTIN_HOW_TO_WORKFLOW_TIP.as_bytes(),
                );
            }
        }
        Ok(dest)
    }

    /// Resolve an agent specifier (explicit path, `~/.config/anix/agents/<name>[.agent]`, or built-in default).
    pub fn resolve_agent_path(&self, spec: Option<&str>) -> io::Result<PathBuf> {
        let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.ensure_default_agent();
        };

        let expanded = workbench_proto::expand_tilde(raw, &self.home_dir);
        if expanded.is_file() {
            return Ok(crate::platform::canonicalize_display(&expanded));
        }

        let rel_cwd = self.cwd.join(&expanded);
        if rel_cwd.is_file() {
            return Ok(crate::platform::canonicalize_display(&rel_cwd));
        }

        for cand in [
            self.config_agents_dir.join(raw),
            self.config_agents_dir.join(format!("{raw}.agent")),
        ] {
            if cand.is_file() {
                return Ok(crate::platform::canonicalize_display(&cand));
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "agent script `{raw}` not found (checked path and `{}`)",
                self.config_agents_dir.display()
            ),
        ))
    }

    /// List available `*.agent` files under `~/.config/anix/agents/`.
    pub fn list_available_agents(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.config_agents_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("agent")
                    && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                {
                    out.push((stem.to_owned(), p));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Discover custom markdown commands (`~/.config/anix/commands/*.md`, `<cwd>/.anix/commands/*.md`)
    /// and skills (`~/.config/anix/skills/*/SKILL.md`, `~/.agents/skills/*/SKILL.md`) for live `/` completion.
    pub fn discover_custom_slash_entries(&self) -> Vec<CustomSlashEntry> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();

        let config_anix = self
            .config_agents_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.home_dir.join(".config/anix"));

        // 1. Project commands (`<cwd>/.anix/commands/*.md`) take highest priority.
        scan_markdown_commands(
            &self.cwd.join(".anix/commands"),
            "project",
            &mut seen,
            &mut out,
        );
        // 2. User commands (`~/.config/anix/commands/*.md`).
        scan_markdown_commands(&config_anix.join("commands"), "user", &mut seen, &mut out);
        // 3. Skills (`~/.config/anix/skills/*/SKILL.md`, `~/.agents/skills/*/SKILL.md`).
        scan_skill_dirs(&config_anix.join("skills"), "skill", &mut seen, &mut out);
        scan_skill_dirs(
            &self.home_dir.join(".agents/skills"),
            "skill",
            &mut seen,
            &mut out,
        );

        out.sort_by(|a, b| a.slash_name.cmp(&b.slash_name));
        out
    }

    /// Build an in-memory draft session without creating any files or directories on disk yet.
    /// Call [`Self::materialize_session`] once the user actually sends their first message.
    pub fn draft_session(
        &self,
        agent_path: PathBuf,
        model: Option<String>,
        provider: Option<String>,
        approval_policy: ApprovalPolicy,
    ) -> (PathBuf, SessionMeta) {
        let id = format!("s-{}", &Uuid::new_v4().simple().to_string()[..10]);
        let session_dir = self.project_sessions_dir().join(&id);
        let now = now_rfc3339();
        let meta = SessionMeta {
            id,
            title: "New session".into(),
            cwd: self.cwd.clone(),
            created_at: now.clone(),
            updated_at: now,
            agent_path,
            model,
            provider,
            reasoning_effort: None,
            acp_profile: None,
            acp_session_id: None,
            acp_mode: None,
            import_source: None,
            external_session_id: None,
            last_context_tokens: None,
            last_context_max_tokens: None,
            reply_seq: 0,
            completion_seq: 0,
            read_seq: 0,
            manually_unread: false,
            last_preview: None,
            parent_session_id: None,
            parent_node: None,
            delegated_by: None,
            workspace_mode: None,
            worktree_branch: None,
            worktree_repo_root: None,
            workflow_run_id: None,
            workflow_step_key: None,
            remote_children: Vec::new(),
            visual_ui_spec_version: 0,
            injected_contexts: std::collections::BTreeMap::new(),
            active_wal: session_dir.join("main.wal.jsonl"),
            active_leaf: None,
            approval_policy,
        };
        (session_dir, meta)
    }

    /// Persist a draft session directory (`branches/`, `inbox/`, `workers/`, `meta.json`) on disk.
    pub fn materialize_session(&self, session_dir: &Path, meta: &SessionMeta) -> io::Result<()> {
        ensure_dir_0700(session_dir)?;
        ensure_dir_0700(&session_dir.join("branches"))?;
        ensure_dir_0700(&session_dir.join("inbox"))?;
        ensure_dir_0700(&session_dir.join("workers"))?;
        save_session_meta(session_dir, meta)
    }

    /// Create and immediately persist a session directory (`main.wal.jsonl`, `branches/`, `inbox/`, `meta.json`).
    pub fn create_session(
        &self,
        agent_path: PathBuf,
        model: Option<String>,
        provider: Option<String>,
        approval_policy: ApprovalPolicy,
    ) -> io::Result<(PathBuf, SessionMeta)> {
        let (session_dir, meta) = self.draft_session(agent_path, model, provider, approval_policy);
        self.materialize_session(&session_dir, &meta)?;
        Ok((session_dir, meta))
    }

    /// Lightweight read-only peek at effective `(model, provider, max_tokens)` from `agent_path`
    /// frontmatter merged with kernel defaults returned by `anix models --json --offline`.
    pub fn preview_agent_defaults(
        &self,
        agent_path: &Path,
        default_provider: Option<&str>,
        default_model: Option<&str>,
        configured: &[ConfiguredProvider],
    ) -> (Option<String>, Option<String>, u32) {
        let mut model: Option<String> = None;
        let mut provider: Option<String> = None;
        let mut max_tokens: Option<u32> = None;

        if let Ok(raw) = fs::read_to_string(agent_path) {
            let mut in_fm = false;
            for line in raw.lines() {
                let t = line.trim();
                if t == "---" {
                    if !in_fm {
                        in_fm = true;
                        continue;
                    } else {
                        break;
                    }
                }
                if !in_fm {
                    continue;
                }
                if let Some((k, v)) = t.split_once(':') {
                    let key = k.trim();
                    let val = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    if val.is_empty() {
                        continue;
                    }
                    match key {
                        "model" if model.is_none() => model = Some(val.to_owned()),
                        "provider" if provider.is_none() => provider = Some(val.to_owned()),
                        "max_tokens" if max_tokens.is_none() => max_tokens = val.parse().ok(),
                        _ => {}
                    }
                }
            }
        }

        if model.is_none() {
            model = default_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if provider.is_none() {
            provider = default_provider
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if let Some(ref m) = model
            && provider.is_none()
        {
            let (parsed_p, parsed_m) = parse_provider_model_spec(m, configured, None);
            if parsed_p.is_some() {
                provider = parsed_p;
                model = Some(parsed_m);
            }
        }

        (model, provider, max_tokens.unwrap_or(256_000))
    }

    /// List all sessions for the current working directory, newest first.
    pub fn list_sessions(&self) -> Vec<SessionSummary> {
        let mut list = read_sessions_in_dir(&self.project_sessions_dir(), true, false, None);
        list.sort_by(|a, b| b.meta.updated_at.cmp(&a.meta.updated_at));
        list
    }

    /// List all sessions across every project under `${XDG_DATA_HOME}/anix/sessions/`, newest first.
    pub fn list_all_sessions(&self) -> Vec<SessionSummary> {
        self.list_all_sessions_inner(false, None)
    }

    /// List all sessions across every project, skipping session directories already held live in memory.
    pub fn list_all_sessions_skip_dirs(&self, skip_dirs: &HashSet<PathBuf>) -> Vec<SessionSummary> {
        self.list_all_sessions_inner(false, Some(skip_dirs))
    }

    fn list_all_sessions_inner(
        &self,
        include_empty: bool,
        skip_dirs: Option<&HashSet<PathBuf>>,
    ) -> Vec<SessionSummary> {
        let Ok(project_dirs) = fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut list = Vec::new();
        for entry in project_dirs.flatten() {
            let pdir = entry.path();
            if !pdir.is_dir() {
                continue;
            }
            let is_cur = pdir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == self.project_slug);
            list.extend(read_sessions_in_dir(
                &pdir,
                is_cur,
                include_empty,
                skip_dirs,
            ));
        }
        list.sort_by(|a, b| b.meta.updated_at.cmp(&a.meta.updated_at));
        list
    }

    /// Delete a saved session directory safely (verifying it lives under `sessions_dir`).
    pub fn delete_session(&self, session_dir: &Path) -> io::Result<()> {
        let root = fs::canonicalize(&self.sessions_dir)?;
        let target = fs::canonicalize(session_dir)?;
        if !target.starts_with(&root) || target == root {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to delete path outside sessions directory",
            ));
        }
        if let Ok(mut cache) = session_summary_cache().lock() {
            cache.remove(session_dir);
            cache.remove(&target);
        }
        fs::remove_dir_all(&target)
    }

    /// Path to persistent cross-session input history (`${XDG_DATA_HOME}/anix-agent/history.jsonl`).
    pub fn history_path(&self) -> PathBuf {
        self.data_dir.join("history.jsonl")
    }

    /// Load up to `max_entries` most recent persistent prompt history entries (oldest -> newest).
    pub fn load_input_history(&self, max_entries: usize) -> Vec<HistoryEntry> {
        let Ok(raw) = fs::read_to_string(self.history_path()) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<HistoryEntry>(trimmed) {
                if entry.text.trim().is_empty() {
                    continue;
                }
                if entries
                    .last()
                    .is_some_and(|prev: &HistoryEntry| prev.text == entry.text)
                {
                    continue;
                }
                entries.push(entry);
            }
        }
        if entries.len() > max_entries {
            entries.drain(0..entries.len() - max_entries);
        }
        entries
    }

    /// Append a submitted prompt to persistent cross-session history (`0600`, JSONL).
    pub fn append_input_history(&self, text: &str) -> io::Result<()> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        ensure_dir_0700(&self.data_dir)?;
        let path = self.history_path();
        let entry = HistoryEntry {
            ts: now_rfc3339(),
            cwd: self.cwd.display().to_string(),
            text: trimmed.to_owned(),
        };
        let line = serde_json::to_string(&entry).map_err(io::Error::other)?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        let mut f = crate::platform::open_private_file(&mut opts, &path)?;
        writeln!(f, "{line}")?;
        Ok(())
    }

    /// Find a session by `"latest"` or exact/prefix ID match (checks current project first, then all).
    /// Also matches `acp_session_id` and `external_session_id` when resuming by external UUID.
    pub fn find_session(&self, query: &str) -> Option<(PathBuf, SessionMeta)> {
        self.find_session_for_acp(query, None)
    }

    /// Find a session, optionally filtering `"latest"` to a specific ACP profile (`--acp <profile> -r`).
    pub fn find_session_for_acp(
        &self,
        query: &str,
        acp_profile: Option<&str>,
    ) -> Option<(PathBuf, SessionMeta)> {
        if query == "latest" {
            let sessions = self.list_sessions();
            if let Some(prof) = acp_profile.map(str::trim).filter(|s| !s.is_empty()) {
                return sessions
                    .into_iter()
                    .find(|s| {
                        s.meta
                            .acp_profile
                            .as_deref()
                            .is_some_and(|p| p.eq_ignore_ascii_case(prof))
                    })
                    .map(|s| (s.session_dir, s.meta));
            }
            return sessions.into_iter().next().map(|s| (s.session_dir, s.meta));
        }

        let matches_query = |m: &SessionMeta| {
            m.id == query
                || m.id.starts_with(query)
                || m.acp_session_id
                    .as_deref()
                    .is_some_and(|sid| sid == query || sid.starts_with(query))
                || m.external_session_id
                    .as_deref()
                    .is_some_and(|sid| sid == query || sid.starts_with(query))
        };

        // Fast O(1) direct path lookup in current project, then O(projects) across all projects
        // (avoids scanning WALs / `acp-bridge.jsonl` just to open or subscribe to a session by ID).
        if !query.is_empty()
            && !query.contains('/')
            && !query.contains('\\')
            && query != "."
            && query != ".."
        {
            let direct_dir = self.project_sessions_dir().join(query);
            if let Some(meta) = read_session_meta_only(&direct_dir)
                && matches_query(&meta)
            {
                return Some((direct_dir, meta));
            }
            if let Ok(project_dirs) = fs::read_dir(&self.sessions_dir) {
                for entry in project_dirs.flatten() {
                    let candidate = entry.path().join(query);
                    if let Some(meta) = read_session_meta_only(&candidate)
                        && matches_query(&meta)
                    {
                        return Some((candidate, meta));
                    }
                }
            }
        }

        // Prefix / external-UUID fallback: scan only `meta.json` (preferring current project and
        // newest `updated_at`) without parsing multi-megabyte ACP bridge logs or WALs.
        if let Some(hit) = find_meta_in_project_dir(&self.project_sessions_dir(), matches_query) {
            return Some(hit);
        }
        let mut best: Option<(PathBuf, SessionMeta)> = None;
        if let Ok(project_dirs) = fs::read_dir(&self.sessions_dir) {
            for entry in project_dirs.flatten() {
                let pdir = entry.path();
                if !pdir.is_dir() {
                    continue;
                }
                if let Some((dir, meta)) = find_meta_in_project_dir(&pdir, matches_query) {
                    let replace = best
                        .as_ref()
                        .is_none_or(|(_, cur)| meta.updated_at > cur.updated_at);
                    if replace {
                        best = Some((dir, meta));
                    }
                }
            }
        }
        best
    }

    /// Find an existing imported static session in this project for `external_id` (deduplication).
    pub fn find_imported_session(&self, external_id: &str) -> Option<(PathBuf, SessionMeta)> {
        find_meta_in_project_dir(&self.project_sessions_dir(), |m| {
            m.acp_profile.is_none() && m.external_session_id.as_deref() == Some(external_id)
        })
    }

    /// Find an existing native ACP session in this project matching `(profile, acp_session_id)`.
    pub fn find_acp_session(
        &self,
        profile: &str,
        acp_session_id: &str,
    ) -> Option<(PathBuf, SessionMeta)> {
        find_meta_in_project_dir(&self.project_sessions_dir(), |m| {
            m.acp_profile
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(profile))
                && m.acp_session_id.as_deref() == Some(acp_session_id)
        })
    }

    /// Allocate a unique branch WAL path under `<session_dir>/branches/`.
    pub fn next_branch_wal_path(&self, session_dir: &Path, name_hint: Option<&str>) -> PathBuf {
        let branches_dir = session_dir.join("branches");
        let _ = ensure_dir_0700(&branches_dir);
        let slug = name_hint
            .map(sanitize_slug)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("fork-{}", &Uuid::new_v4().simple().to_string()[..6]));
        let mut candidate = branches_dir.join(format!("{slug}.wal.jsonl"));
        if candidate.exists() {
            candidate = branches_dir.join(format!(
                "{slug}-{}.wal.jsonl",
                &Uuid::new_v4().simple().to_string()[..4]
            ));
        }
        candidate
    }
}

pub fn save_session_meta(session_dir: &Path, meta: &SessionMeta) -> io::Result<()> {
    let dest = session_dir.join("meta.json");
    let mut normalized = meta.clone();
    normalized.cwd = normalize_cwd_path(&normalized.cwd);
    if let Some(ref rr) = normalized.worktree_repo_root {
        normalized.worktree_repo_root = Some(normalize_cwd_path(rr));
    }
    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    workbench_proto::write_file_atomic_0600(&dest, json.as_bytes())
}

/// Filename for persistent per-session `--message-id` idempotent turn deduplication (covers both
/// native `anix` and ACP sessions across daemon restarts).
pub const MESSAGE_DEDUP_FILE: &str = "message_dedup.json";
const MAX_MESSAGE_DEDUP_ENTRIES: usize = 256;

/// Persistent record of a single idempotent `session send --message-id <id>` turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDedupRecord {
    pub message_id: String,
    pub text_sha256: String,
    /// `"running"` | `"done"` | `"error"`
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub pre_turns: u64,
    #[serde(default)]
    pub pre_completion_seq: u64,
    #[serde(default)]
    pub pre_reply_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_id_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_id_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_step_key: Option<String>,
}

/// Compute lowercase hex SHA-256 of a prompt body for `--message-id` conflict detection.
pub fn prompt_text_sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Load persisted `--message-id` records for a session directory (empty map if absent).
pub fn load_session_message_dedup(
    session_dir: &Path,
) -> std::collections::BTreeMap<String, MessageDedupRecord> {
    let path = session_dir.join(MESSAGE_DEDUP_FILE);
    let Ok(raw) = fs::read_to_string(&path) else {
        return std::collections::BTreeMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Atomically persist `--message-id` dedup records (`0600`, bounded to newest 256 entries).
pub fn save_session_message_dedup(
    session_dir: &Path,
    records: &std::collections::BTreeMap<String, MessageDedupRecord>,
) -> io::Result<()> {
    let mut bounded = records.clone();
    while bounded.len() > MAX_MESSAGE_DEDUP_ENTRIES {
        let Some(oldest_key) = bounded
            .iter()
            .min_by(|(_, a), (_, b)| a.updated_at.cmp(&b.updated_at))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        bounded.remove(&oldest_key);
    }
    let json = serde_json::to_string_pretty(&bounded)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    workbench_proto::write_file_atomic_0600(&session_dir.join(MESSAGE_DEDUP_FILE), json.as_bytes())
}

/// Resolve the Layer 1 `anix` executable path (`--anix-bin` > `$ANIX_BIN` > `$PATH` > `~/.local/bin/anix` > sibling).
pub fn resolve_anix_bin(explicit: Option<&Path>) -> io::Result<PathBuf> {
    workbench_proto::resolve_anix_bin(explicit)
}

/// Locate the ACP bridge executable (explicit flag -> `$ANIX_ACP_BIN` -> current unified `anix-agent` binary).
pub fn resolve_anix_acp_bin(explicit: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(p) = explicit {
        if let Some(found) = crate::platform::resolve_exe_candidate(p) {
            return Ok(found);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("explicit --acp-bin `{}` is not executable", p.display()),
        ));
    }
    if let Ok(env_p) = env::var("ANIX_ACP_BIN")
        && !env_p.trim().is_empty()
    {
        let p = PathBuf::from(env_p.trim());
        if let Some(found) = crate::platform::resolve_exe_candidate(&p) {
            return Ok(found);
        }
    }
    env::current_exe()
}

pub fn now_rfc3339() -> String {
    workbench_proto::now_rfc3339()
}

/// Format an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS...Z`) into a crisp relative label
/// (`just now`, `5m ago`, `3h ago`, `2d ago`).
pub fn format_relative_time(rfc3339: &str) -> String {
    let Some(ts_secs) = workbench_proto::parse_rfc3339_unix(rfc3339) else {
        return rfc3339.chars().take(10).collect();
    };
    let now_secs = workbench_proto::now_unix_secs();
    let diff = now_secs.saturating_sub(ts_secs);
    if diff < 60 {
        "just now".into()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 86_400 * 30 {
        format!("{}d ago", diff / 86_400)
    } else {
        rfc3339.chars().take(10).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

#[derive(Debug, Clone)]
struct CachedSessionEntry {
    meta_stamp: FileStamp,
    wal_stamp: Option<FileStamp>,
    bridge_stamp: Option<FileStamp>,
    journal_stamp: Option<FileStamp>,
    branches_stamp: Option<FileStamp>,
    is_empty: bool,
    summary: SessionSummary,
}

fn session_summary_cache() -> &'static Mutex<HashMap<PathBuf, CachedSessionEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedSessionEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: md.modified().ok(),
        len: md.len(),
    })
}

fn read_session_meta_only(session_dir: &Path) -> Option<SessionMeta> {
    let raw = fs::read_to_string(session_dir.join("meta.json")).ok()?;
    let mut meta = serde_json::from_str::<SessionMeta>(&raw).ok()?;
    meta.cwd = normalize_cwd_path(&meta.cwd);
    if let Some(ref rr) = meta.worktree_repo_root {
        meta.worktree_repo_root = Some(normalize_cwd_path(rr));
    }
    Some(meta)
}

fn find_meta_in_project_dir<F>(project_dir: &Path, predicate: F) -> Option<(PathBuf, SessionMeta)>
where
    F: Fn(&SessionMeta) -> bool,
{
    let entries = fs::read_dir(project_dir).ok()?;
    let mut best: Option<(PathBuf, SessionMeta)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(meta) = read_session_meta_only(&dir) else {
            continue;
        };
        if !predicate(&meta) {
            continue;
        }
        let replace = best
            .as_ref()
            .is_none_or(|(_, cur)| meta.updated_at > cur.updated_at);
        if replace {
            best = Some((dir, meta));
        }
    }
    best
}

fn read_sessions_in_dir(
    project_dir: &Path,
    is_current_project: bool,
    include_empty: bool,
    skip_dirs: Option<&HashSet<PathBuf>>,
) -> Vec<SessionSummary> {
    let Ok(entries) = fs::read_dir(project_dir) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if skip_dirs.is_some_and(|s| s.contains(&dir)) {
            continue;
        }
        let meta_path = dir.join("meta.json");
        let Some(meta_stamp) = file_stamp(&meta_path) else {
            if let Ok(mut cache) = session_summary_cache().lock() {
                cache.remove(&dir);
            }
            continue;
        };

        // Fast stat-only cache validation: untouched session directories never re-read or
        // JSON-parse `meta.json`, WALs, `timeline.jsonl`, or multi-megabyte `acp-bridge.jsonl`.
        let cached_hit = session_summary_cache()
            .lock()
            .ok()
            .and_then(|cache| cache.get(&dir).cloned())
            .filter(|c| c.meta_stamp == meta_stamp);
        if let Some(cached) = cached_hit {
            let wal_ok = file_stamp(&cached.summary.meta.active_wal) == cached.wal_stamp;
            let bridge_ok = cached.summary.meta.acp_profile.is_none()
                || file_stamp(&dir.join("acp-bridge.jsonl")) == cached.bridge_stamp;
            let journal_ok = cached.summary.meta.last_preview.is_some()
                || file_stamp(&dir.join(crate::workbench::timeline::TIMELINE_JOURNAL_FILE))
                    == cached.journal_stamp;
            let branches_ok =
                !cached.is_empty || file_stamp(&dir.join("branches")) == cached.branches_stamp;
            if wal_ok && bridge_ok && journal_ok && branches_ok {
                if include_empty || !cached.is_empty {
                    let mut summary = cached.summary;
                    summary.is_current_project = is_current_project;
                    list.push(summary);
                }
                continue;
            }
        }

        let Ok(raw) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(mut meta) = serde_json::from_str::<SessionMeta>(&raw) else {
            continue;
        };
        meta.cwd = normalize_cwd_path(&meta.cwd);
        if let Some(ref rr) = meta.worktree_repo_root {
            meta.worktree_repo_root = Some(normalize_cwd_path(rr));
        }
        let wal_stamp = file_stamp(&meta.active_wal);
        let bridge_stamp = if meta.acp_profile.is_some() {
            file_stamp(&dir.join("acp-bridge.jsonl"))
        } else {
            None
        };
        let journal_stamp = if meta.last_preview.is_none() {
            file_stamp(&dir.join(crate::workbench::timeline::TIMELINE_JOURNAL_FILE))
        } else {
            None
        };
        let empty = is_session_empty(&dir, &meta);
        let branches_stamp = if empty {
            file_stamp(&dir.join("branches"))
        } else {
            None
        };
        let wal_bytes = wal_stamp.map_or(0, |s| s.len);
        let mut turn_count = if empty {
            0
        } else {
            count_wal_steps(&meta.active_wal)
        };
        if !empty && meta.acp_profile.is_some() {
            let bridge = inspect_acp_bridge_log(&dir.join("acp-bridge.jsonl"));
            if turn_count == 0 && bridge.turn_count > 0 {
                turn_count = bridge.turn_count;
            }
            if meta.model.is_none() {
                meta.model = bridge.model;
            }
            if meta.last_context_tokens.is_none()
                && let Some(ctx) = bridge.context
            {
                meta.last_context_tokens = Some(ctx.tokens);
                meta.last_context_max_tokens = Some(ctx.max_tokens);
            }
        }
        if let Some(ref existing) = meta.last_preview {
            if existing.contains("](") || existing.contains("| ") {
                let cleaned = summarize_reply_preview(existing);
                if cleaned.is_some() && cleaned.as_deref() != Some(existing.as_str()) {
                    meta.last_preview = cleaned;
                }
            }
        } else if !empty {
            let backfilled = extract_last_preview_from_timeline_journal(
                &dir.join(crate::workbench::timeline::TIMELINE_JOURNAL_FILE),
            )
            .or_else(|| {
                if wal_bytes > 0 {
                    crate::wal_view::load_last_assistant_reply(&meta.active_wal, meta.active_leaf)
                        .and_then(|s| summarize_reply_preview(&s))
                } else {
                    None
                }
            });
            if backfilled.is_some() {
                meta.last_preview = backfilled;
            }
        }
        let project_label = meta
            .cwd
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| meta.cwd.display().to_string());
        let summary = SessionSummary {
            meta,
            session_dir: dir.clone(),
            wal_bytes,
            turn_count,
            project_label,
            is_current_project,
        };
        if let Ok(mut cache) = session_summary_cache().lock() {
            cache.insert(
                dir,
                CachedSessionEntry {
                    meta_stamp,
                    wal_stamp,
                    bridge_stamp,
                    journal_stamp,
                    branches_stamp,
                    is_empty: empty,
                    summary: summary.clone(),
                },
            );
        }
        if include_empty || !empty {
            list.push(summary);
        }
    }
    list
}

/// Returns `true` when a session directory has no user/assistant/tool messages yet, no forked
/// branch WALs, and no active ACP session state (e.g. a freshly opened workbench where the user
/// immediately ran `/resume` or quit).
pub fn is_session_empty(session_dir: &Path, meta: &SessionMeta) -> bool {
    if meta.parent_session_id.is_some() || meta.delegated_by.is_some() {
        return false;
    }
    if meta.acp_profile.is_some() {
        if meta
            .acp_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return false;
        }
        let bridge_log = session_dir.join("acp-bridge.jsonl");
        if fs::metadata(&bridge_log).is_ok_and(|m| m.len() > 0) {
            return false;
        }
    }
    if count_wal_steps(&meta.active_wal) > 0 {
        return false;
    }
    if let Ok(raw) = fs::read_to_string(&meta.active_wal)
        && raw.contains("\"type\":\"branch_base\"")
    {
        return false;
    }
    let branches_dir = session_dir.join("branches");
    if let Ok(entries) = fs::read_dir(&branches_dir)
        && entries.flatten().any(|e| {
            e.path()
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".wal.jsonl"))
        })
    {
        return false;
    }
    true
}

/// Infer external import origin (`"agy"` / `"claude"` / `"codex"`) for static `/import` WAL
/// snapshots, including legacy sessions written before `meta.import_source` existed.
pub fn effective_import_source(meta: &SessionMeta) -> Option<String> {
    if let Some(ref src) = meta.import_source
        && !src.trim().is_empty()
    {
        return Some(src.clone());
    }
    if meta.acp_profile.is_some() {
        return None;
    }
    for prefix in ["[agy] ", "[claude] ", "[codex] "] {
        if meta.title.starts_with(prefix) {
            return Some(
                prefix
                    .trim_matches(|c| c == '[' || c == ']' || c == ' ')
                    .to_owned(),
            );
        }
    }
    None
}

/// Per-assistant-turn provenance recovered from an external ACP transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpTurnMeta {
    pub model: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Aggregated historical telemetry for an ACP session recovered from `acp-bridge.jsonl` and
/// (when available, e.g. Antigravity) the peer's local on-disk transcript.
#[derive(Debug, Clone, Default)]
pub struct AcpSessionTelemetry {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context: Option<anix_proto::trace::ContextWatermark>,
    pub usage: Option<anix_proto::provider::TokenUsage>,
    pub turn_count: usize,
    pub per_turn_models: Vec<AcpTurnMeta>,
}

#[derive(Debug, Default)]
struct BridgeLogSummary {
    model: Option<String>,
    context: Option<anix_proto::trace::ContextWatermark>,
    context_ts: Option<String>,
    usage: Option<anix_proto::provider::TokenUsage>,
    turn_count: usize,
}

/// Parse an ACP/vendor `usage` JSON payload into normalized inclusive-input `TokenUsage`.
pub fn parse_acp_usage_value(v: &serde_json::Value) -> Option<anix_proto::provider::TokenUsage> {
    let raw_input = v
        .get("inputTokens")
        .or_else(|| v.get("input_tokens"))
        .or_else(|| v.get("promptTokens"))
        .or_else(|| v.get("prompt_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let output = v
        .get("outputTokens")
        .or_else(|| v.get("output_tokens"))
        .or_else(|| v.get("completionTokens"))
        .or_else(|| v.get("completion_tokens"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let cached = v
        .get("cachedReadTokens")
        .or_else(|| v.get("cached_tokens"))
        .or_else(|| v.get("cached_input_tokens"))
        .or_else(|| v.get("cache_read_input_tokens"))
        .or_else(|| v.get("cacheReadTokens"))
        .and_then(serde_json::Value::as_u64)
        .filter(|&n| n > 0);
    let cache_write = v
        .get("cachedWriteTokens")
        .or_else(|| v.get("cache_write_tokens"))
        .or_else(|| v.get("cache_creation_input_tokens"))
        .or_else(|| v.get("cache_write_input_tokens"))
        .or_else(|| v.get("cacheWriteTokens"))
        .and_then(serde_json::Value::as_u64)
        .filter(|&n| n > 0);
    let reasoning = v
        .get("thoughtTokens")
        .or_else(|| v.get("thoughtsTokens"))
        .or_else(|| v.get("reasoning_tokens"))
        .or_else(|| v.get("reasoning_output_tokens"))
        .or_else(|| {
            v.get("output_tokens_details").and_then(|d| {
                d.get("thinking_tokens")
                    .or_else(|| d.get("reasoning_tokens"))
            })
        })
        .and_then(serde_json::Value::as_u64)
        .filter(|&n| n > 0);
    let total_tokens = v
        .get("totalTokens")
        .or_else(|| v.get("total_tokens"))
        .and_then(serde_json::Value::as_u64)
        .filter(|&n| n > 0);
    let cost = v.get("cost").and_then(|c| {
        if let Some(n) = c.as_f64().filter(|x| x.is_finite() && *x >= 0.0) {
            return Some(n);
        }
        let obj = c.as_object()?;
        if let Some(cur) = obj.get("currency").and_then(serde_json::Value::as_str)
            && !cur.trim().is_empty()
            && !cur.eq_ignore_ascii_case("USD")
        {
            return None;
        }
        obj.get("amount")
            .or_else(|| obj.get("usd"))
            .and_then(serde_json::Value::as_f64)
            .filter(|x| x.is_finite() && *x >= 0.0)
    });

    if raw_input == 0 && output == 0 && cached.is_none() && reasoning.is_none() && cost.is_none() {
        return None;
    }

    let cached_sum = cached.unwrap_or(0).saturating_add(cache_write.unwrap_or(0));
    let input_is_exclusive = if cached_sum == 0 {
        false
    } else if raw_input < cached_sum {
        true
    } else if let Some(total) = total_tokens {
        let thought = reasoning.unwrap_or(0);
        let excl_base = raw_input.saturating_add(cached_sum).saturating_add(output);
        let incl_base = raw_input.saturating_add(output);
        let dist_excl = total
            .abs_diff(excl_base)
            .min(total.abs_diff(excl_base.saturating_add(thought)));
        let dist_incl = total
            .abs_diff(incl_base)
            .min(total.abs_diff(incl_base.saturating_add(thought)));
        dist_excl < dist_incl
    } else {
        // Anthropic-style `cache_read_input_tokens` / `cache_creation_input_tokens` are always
        // reported exclusively outside `input_tokens`.
        v.get("cache_read_input_tokens").is_some() || v.get("cache_creation_input_tokens").is_some()
    };
    let input = if input_is_exclusive {
        raw_input.saturating_add(cached_sum)
    } else {
        raw_input
    };

    Some(anix_proto::provider::TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cached_tokens: cached,
        cache_write_tokens: cache_write,
        reasoning_tokens: reasoning,
        cost,
    })
}

fn inspect_acp_bridge_log(path: &Path) -> BridgeLogSummary {
    let mut out = BridgeLogSummary::default();
    let Ok(file) = fs::File::open(path) else {
        return out;
    };
    let mut acc_usage = anix_proto::provider::TokenUsage::default();
    let mut has_usage = false;
    let reader = io::BufReader::new(file);
    for line in io::BufRead::lines(reader).map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        match v.get("event").and_then(serde_json::Value::as_str) {
            Some("bridge_started") => {
                if let Some(m) = v.get("model").and_then(serde_json::Value::as_str)
                    && !m.trim().is_empty()
                {
                    out.model = Some(m.trim().to_owned());
                }
            }
            Some("usage_update") => {
                let used = v.get("used").and_then(serde_json::Value::as_u64);
                let size = v.get("size").and_then(serde_json::Value::as_u64);
                if let (Some(u), Some(s)) = (used, size)
                    && s > 0
                {
                    out.context = Some(anix_proto::trace::ContextWatermark {
                        tokens: u,
                        max_tokens: s.min(u32::MAX as u64) as u32,
                    });
                    out.context_ts = v
                        .get("ts")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned);
                }
            }
            Some("prompt_done") => {
                out.turn_count = out.turn_count.saturating_add(1);
                if let Some(m) = v.get("model").and_then(serde_json::Value::as_str)
                    && !m.trim().is_empty()
                {
                    out.model = Some(m.trim().to_owned());
                }
                if let Some(u) = v.get("usage").and_then(parse_acp_usage_value) {
                    acc_usage.add_assign(&u);
                    has_usage = true;
                }
            }
            Some("prompt_start" | "turn_end") => {
                out.turn_count = out.turn_count.saturating_add(1);
            }
            _ => {}
        }
    }
    if has_usage {
        out.usage = Some(acc_usage);
    }
    out
}

/// Split an Antigravity transcript model identifier such as `"gemini-4-neon-high"` into its base
/// ACP model ID (`"gemini-4-neon"`) and reasoning effort tier (`Some("high")`).
pub fn split_agy_model_and_effort(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    const EFFORT_SUFFIXES: [&str; 7] = [
        "-minimal", "-low", "-medium", "-high", "-max", "-xhigh", "-off",
    ];
    let lower = trimmed.to_ascii_lowercase();
    for suf in EFFORT_SUFFIXES {
        if lower.ends_with(suf) && trimmed.len() > suf.len() {
            let base = &trimmed[..trimmed.len() - suf.len()];
            let effort = &suf[1..];
            return (base.to_owned(), Some(effort.to_owned()));
        }
    }
    (trimmed.to_owned(), None)
}

/// Best-known authoritative context window capacity for external ACP models when no live
/// `usage_update.size` has been observed yet. Returns `None` rather than guessing an arbitrary
/// `256_000` fallback.
pub fn infer_acp_context_window(acp_profile: &str, model: Option<&str>) -> Option<u32> {
    let m = model.unwrap_or("").trim().to_ascii_lowercase();
    if m.starts_with("gemini-") || m.contains("/gemini-") {
        return Some(1_048_576);
    }
    if m.starts_with("claude-") || m.contains("/claude-") {
        if m.contains("1m") {
            return Some(1_000_000);
        }
        return Some(200_000);
    }
    if m.starts_with("gpt-6") || m.contains("/gpt-6") {
        return Some(475_000);
    }
    if m.starts_with("gpt-5") || m.contains("/gpt-5") || m.contains("codex") {
        return Some(400_000);
    }
    if m.starts_with("deepseek-") || m.contains("/deepseek-") {
        return Some(131_072);
    }
    if acp_profile.eq_ignore_ascii_case("agy") && m.is_empty() {
        return None;
    }
    None
}

/// Inspect historical ACP telemetry from `acp-bridge.jsonl` and (for `agy`) Antigravity's local
/// `transcript.jsonl`, enabling accurate initial model restoration, context occupancy, token
/// usage, and per-turn model provenance before the first live `usage_update` arrives.
pub fn inspect_acp_session_telemetry(
    home_dir: &Path,
    session_dir: Option<&Path>,
    acp_profile: &str,
    acp_session_id: Option<&str>,
) -> AcpSessionTelemetry {
    let mut out = AcpSessionTelemetry::default();
    let bridge = session_dir
        .map(|d| inspect_acp_bridge_log(&d.join("acp-bridge.jsonl")))
        .unwrap_or_default();

    out.model = bridge.model.clone();
    out.context = bridge.context;
    out.usage = bridge.usage;
    out.turn_count = bridge.turn_count;

    if acp_profile.eq_ignore_ascii_case("agy")
        && let Some(conv_id) = acp_session_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some(transcript) = crate::import::find_agy_transcript(home_dir, conv_id)
        && let Ok(file) = fs::File::open(&transcript)
    {
        let reader = io::BufReader::new(file);
        let mut last_model: Option<String> = None;
        let mut last_effort: Option<String> = None;
        let mut last_ctx_tokens: Option<u64> = None;
        let mut last_ts: Option<String> = None;
        let mut total_in = 0u64;
        let mut total_cache = 0u64;
        let mut total_out = 0u64;
        let mut turns = 0usize;
        let mut per_turn = Vec::new();

        for line in io::BufRead::lines(reader).map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.contains("\"PLANNER_RESPONSE\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            if v.get("type").and_then(serde_json::Value::as_str) != Some("PLANNER_RESPONSE") {
                continue;
            }
            turns = turns.saturating_add(1);
            let mut turn_base_model = None;
            if let Some(raw_m) = v.get("model").and_then(serde_json::Value::as_str)
                && !raw_m.trim().is_empty()
            {
                let (base, eff) = split_agy_model_and_effort(raw_m);
                turn_base_model = Some(base.clone());
                last_model = Some(base);
                last_effort = eff;
            }
            let in_tok = v
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let cache_tok = v
                .get("cache_read_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let out_tok = v
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            total_in = total_in.saturating_add(in_tok);
            total_cache = total_cache.saturating_add(cache_tok);
            total_out = total_out.saturating_add(out_tok);
            let step_ctx = in_tok.saturating_add(cache_tok).saturating_add(out_tok);
            if step_ctx > 0 {
                last_ctx_tokens = Some(step_ctx);
            }
            if let Some(ts) = v.get("created_at").and_then(serde_json::Value::as_str) {
                last_ts = Some(ts.to_owned());
            }
            let has_visible_text = v
                .get("content")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|c| !c.trim().is_empty());
            if has_visible_text {
                per_turn.push(AcpTurnMeta {
                    model: turn_base_model,
                    input_tokens: (in_tok + cache_tok > 0).then_some(in_tok + cache_tok),
                    output_tokens: (out_tok > 0).then_some(out_tok),
                });
            }
        }

        if last_model.is_some() {
            out.model = last_model;
        }
        if last_effort.is_some() {
            out.effort = last_effort;
        }
        if turns > out.turn_count {
            out.turn_count = turns;
        }
        if total_in > 0 || total_cache > 0 || total_out > 0 {
            out.usage = Some(anix_proto::provider::TokenUsage {
                input_tokens: total_in.saturating_add(total_cache),
                output_tokens: total_out,
                cached_tokens: (total_cache > 0).then_some(total_cache),
                cache_write_tokens: None,
                reasoning_tokens: None,
                cost: None,
            });
        }
        out.per_turn_models = per_turn;

        // Prefer whichever context watermark is fresher (bridge `usage_update` vs transcript).
        let bridge_is_fresher = match (bridge.context_ts.as_deref(), last_ts.as_deref()) {
            (Some(bts), Some(tts)) => bts >= tts,
            (Some(_), None) => true,
            _ => false,
        };
        if !bridge_is_fresher && let Some(ctx_toks) = last_ctx_tokens {
            let max_toks = bridge
                .context
                .map(|c| c.max_tokens)
                .or_else(|| infer_acp_context_window(acp_profile, out.model.as_deref()))
                .unwrap_or(0);
            if max_toks > 0 {
                out.context = Some(anix_proto::trace::ContextWatermark {
                    tokens: ctx_toks,
                    max_tokens: max_toks,
                });
            }
        }
    } else if acp_profile.eq_ignore_ascii_case("dsh")
        && let Some(conv_id) = acp_session_id.map(str::trim).filter(|s| !s.is_empty())
    {
        let tel = crate::import::inspect_dsh_session_telemetry(home_dir, conv_id);
        if out.model.is_none() && tel.model.is_some() {
            out.model = tel.model;
        }
        if out.effort.is_none() && tel.effort.is_some() {
            out.effort = tel.effort;
        }
        if tel.turn_count > out.turn_count {
            out.turn_count = tel.turn_count;
        }
        if tel.input_tokens > 0 || tel.output_tokens > 0 {
            out.usage = Some(anix_proto::provider::TokenUsage {
                input_tokens: tel.input_tokens,
                output_tokens: tel.output_tokens,
                cached_tokens: (tel.cached_tokens > 0).then_some(tel.cached_tokens),
                cache_write_tokens: None,
                reasoning_tokens: None,
                cost: None,
            });
        }
        if out.context.is_none()
            && let (Some(toks), Some(max_toks)) = (tel.context_tokens, tel.context_window)
            && max_toks > 0
        {
            out.context = Some(anix_proto::trace::ContextWatermark {
                tokens: toks,
                max_tokens: max_toks,
            });
        }
    } else if acp_profile.eq_ignore_ascii_case("codex")
        && let Some(conv_id) = acp_session_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some(rollout) = crate::import::find_codex_rollout_file(home_dir, conv_id)
        && let Ok(reader) = crate::import::open_maybe_zstd_reader(&rollout)
    {
        let mut last_model: Option<String> = None;
        let mut total_usage: Option<anix_proto::provider::TokenUsage> = None;
        let mut last_ctx_tokens: Option<u64> = None;
        let mut ctx_window: Option<u32> = None;
        let mut turns = 0usize;
        for line in io::BufRead::lines(reader).map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || (!trimmed.contains("\"token_count\"") && !trimmed.contains("\"turn_context\""))
            {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            let Some(pl) = v.get("payload") else {
                continue;
            };
            match v.get("type").and_then(serde_json::Value::as_str) {
                Some("turn_context") => {
                    if let Some(m) = pl.get("model").and_then(serde_json::Value::as_str)
                        && !m.trim().is_empty()
                    {
                        last_model = Some(m.trim().to_owned());
                    }
                }
                Some("event_msg")
                    if pl.get("type").and_then(serde_json::Value::as_str)
                        == Some("token_count") =>
                {
                    let Some(info) = pl.get("info") else {
                        continue;
                    };
                    turns = turns.saturating_add(1);
                    if let Some(tot) = info
                        .get("total_token_usage")
                        .and_then(parse_acp_usage_value)
                    {
                        total_usage = Some(tot);
                    }
                    if let Some(last_u) =
                        info.get("last_token_usage").and_then(parse_acp_usage_value)
                    {
                        let step = last_u.input_tokens.saturating_add(last_u.output_tokens);
                        if step > 0 {
                            last_ctx_tokens = Some(step);
                        }
                    }
                    if let Some(w) = info
                        .get("model_context_window")
                        .and_then(serde_json::Value::as_u64)
                        && w > 0
                    {
                        ctx_window = Some(w.min(u32::MAX as u64) as u32);
                    }
                }
                _ => {}
            }
        }
        if out.model.is_none() && last_model.is_some() {
            out.model = last_model;
        }
        if turns > out.turn_count {
            out.turn_count = turns;
        }
        if let Some(u) = total_usage {
            let cur = out
                .usage
                .map(|x| x.input_tokens.saturating_add(x.output_tokens))
                .unwrap_or(0);
            if u.input_tokens.saturating_add(u.output_tokens) >= cur {
                out.usage = Some(u);
            }
        }
        if out.context.is_none()
            && let Some(toks) = last_ctx_tokens
            && let Some(max_toks) =
                ctx_window.or_else(|| infer_acp_context_window(acp_profile, out.model.as_deref()))
            && max_toks > 0
        {
            out.context = Some(anix_proto::trace::ContextWatermark {
                tokens: toks,
                max_tokens: max_toks,
            });
        }
    } else if acp_profile.eq_ignore_ascii_case("claude")
        && let Some(conv_id) = acp_session_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some(transcript) = crate::import::find_claude_transcript(home_dir, conv_id)
        && let Ok(file) = fs::File::open(&transcript)
    {
        let mut msg_id_to_idx: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut msg_usages: Vec<anix_proto::provider::TokenUsage> = Vec::new();
        let mut last_model: Option<String> = None;
        for line in io::BufRead::lines(io::BufReader::new(file)).map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.contains("\"usage\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            let Some(msg) = v.get("message") else {
                continue;
            };
            if let Some(m) = msg.get("model").and_then(serde_json::Value::as_str)
                && !m.trim().is_empty()
            {
                last_model = Some(m.trim().to_owned());
            }
            let Some(u) = msg.get("usage").and_then(parse_acp_usage_value) else {
                continue;
            };
            if let Some(mid) = msg
                .get("id")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if let Some(&idx) = msg_id_to_idx.get(mid) {
                    let prev = &msg_usages[idx];
                    if u.input_tokens.saturating_add(u.output_tokens)
                        >= prev.input_tokens.saturating_add(prev.output_tokens)
                    {
                        msg_usages[idx] = u;
                    }
                } else {
                    msg_id_to_idx.insert(mid.to_owned(), msg_usages.len());
                    msg_usages.push(u);
                }
            } else {
                msg_usages.push(u);
            }
        }
        let mut acc = anix_proto::provider::TokenUsage::default();
        let mut last_ctx_tokens: Option<u64> = None;
        for u in &msg_usages {
            let step = u.input_tokens.saturating_add(u.output_tokens);
            if step > 0 {
                last_ctx_tokens = Some(step);
            }
            acc.add_assign(u);
        }
        let has_usage = !msg_usages.is_empty();
        let turns = msg_usages.len();
        if out.model.is_none() && last_model.is_some() {
            out.model = last_model;
        }
        if turns > out.turn_count {
            out.turn_count = turns;
        }
        if has_usage {
            let cur = out
                .usage
                .map(|x| x.input_tokens.saturating_add(x.output_tokens))
                .unwrap_or(0);
            if acc.input_tokens.saturating_add(acc.output_tokens) >= cur {
                out.usage = Some(acc);
            }
        }
        if out.context.is_none()
            && let Some(toks) = last_ctx_tokens
            && let Some(max_toks) = infer_acp_context_window(acp_profile, out.model.as_deref())
            && max_toks > 0
        {
            out.context = Some(anix_proto::trace::ContextWatermark {
                tokens: toks,
                max_tokens: max_toks,
            });
        }
    }

    out
}

fn count_wal_steps(wal_path: &Path) -> usize {
    let Ok(raw) = fs::read_to_string(wal_path) else {
        return 0;
    };
    raw.lines()
        .filter(|l| l.contains("\"type\":\"message\"") && !l.contains("\"role\":\"system\""))
        .count()
}

fn scan_markdown_commands(
    dir: &Path,
    tag: &'static str,
    seen: &mut std::collections::HashSet<String>,
    out: &mut Vec<CustomSlashEntry>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let slash_name = format!("/{stem}");
        if !seen.insert(slash_name.clone()) {
            continue;
        }
        let desc = extract_md_description(&p)
            .unwrap_or_else(|| format!("Custom command from {}", p.display()));
        out.push(CustomSlashEntry {
            slash_name,
            description: format!("{desc} ({tag})"),
            source_tag: tag,
            kind: CustomSlashKind::Command(p),
        });
    }
}

fn scan_skill_dirs(
    dir: &Path,
    tag: &'static str,
    seen: &mut std::collections::HashSet<String>,
    out: &mut Vec<CustomSlashEntry>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let sub = entry.path();
        if !sub.is_dir() {
            continue;
        }
        let skill_md = sub.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let Some(name) = sub.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let slash_name = format!("/{name}");
        if !seen.insert(slash_name.clone()) {
            continue;
        }
        let desc =
            extract_md_description(&skill_md).unwrap_or_else(|| format!("Run skill `{name}`"));
        out.push(CustomSlashEntry {
            slash_name,
            description: format!("{desc} ({tag})"),
            source_tag: tag,
            kind: CustomSlashKind::Skill(skill_md),
        });
    }
}

fn extract_md_description(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---")
        && let Some((fm, body)) = rest.split_once("\n---")
    {
        for line in fm.lines() {
            let l = line.trim();
            if let Some(v) = l.strip_prefix("description:") {
                let clean = v.trim().trim_matches(|c| c == '"' || c == '\'');
                if !clean.is_empty() {
                    return Some(clean.chars().take(80).collect());
                }
            }
        }
        return first_meaningful_line(body);
    }
    first_meaningful_line(trimmed)
}

fn first_meaningful_line(body: &str) -> Option<String> {
    for line in body.lines() {
        let clean = line.trim().trim_start_matches('#').trim();
        if !clean.is_empty() {
            return Some(clean.chars().take(80).collect());
        }
    }
    None
}

pub fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    crate::platform::ensure_dir_0700(dir)
}

pub fn is_executable(path: &Path) -> bool {
    crate::platform::is_executable(path)
}

fn compute_project_slug(cwd: &Path) -> String {
    let base = cwd
        .file_name()
        .map(|s| sanitize_slug(&s.to_string_lossy()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".into());
    let mut hasher = Sha256::new();
    hasher.update(cwd.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{base}-{hex}")
}

fn sanitize_slug(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_provider_model_specs_and_dialects() {
        let providers = vec![
            ConfiguredProvider {
                name: "ds".into(),
                bin: Some("anix-provider-openai-compat".into()),
                models: vec!["deepseek-v4.1".into(), "deepseek-r1".into()],
            },
            ConfiguredProvider {
                name: "my-claude".into(),
                bin: Some("anix-provider-anthropic".into()),
                models: vec!["claude-sonnet-4-6".into(), "claude-opus-4-6".into()],
            },
            ConfiguredProvider {
                name: "openrouter".into(),
                bin: Some("anix-provider-openai-compat".into()),
                models: vec!["anthropic/claude-opus-4-6".into()],
            },
        ];
        assert_eq!(providers[0].inferred_dialect(), Some("openai-compat"));
        assert_eq!(providers[1].inferred_dialect(), Some("anthropic"));

        assert_eq!(
            parse_provider_model_spec("my-claude/claude-opus-4-6", &providers, Some("ds")),
            (Some("my-claude".into()), "claude-opus-4-6".into())
        );
        assert_eq!(
            parse_provider_model_spec(
                "openrouter/anthropic/claude-opus-4-6",
                &providers,
                Some("ds")
            ),
            (
                Some("openrouter".into()),
                "anthropic/claude-opus-4-6".into()
            )
        );
        assert_eq!(
            parse_provider_model_spec("claude-sonnet-4-6", &providers, Some("ds")),
            (Some("my-claude".into()), "claude-sonnet-4-6".into())
        );
        assert_eq!(
            format_provider_model(Some("ds"), "deepseek-v4.1"),
            "ds/deepseek-v4.1"
        );
        assert_eq!(
            format_provider_model(Some("ds"), "ds/deepseek-v4.1"),
            "ds/deepseek-v4.1"
        );
        // Regression: Chinese/non-ASCII model input whose UTF-8 byte boundary cuts across
        // `prefix.len()` (e.g. `"acp:agy/"` = 8 bytes inside `'的'` at bytes 6..9) MUST NOT panic!
        assert_eq!(
            format_provider_model(Some("acp:agy"), "中文的模型"),
            "acp:agy/中文的模型"
        );
        assert_eq!(
            format_provider_model(Some("acp:agy"), "ACP:AGY/中文的模型"),
            "acp:agy/中文的模型"
        );

        // Bare model discovered only in `models_cache` auto-routes to its unique configured provider.
        let mut cache = crate::models::ModelsCacheFile::default();
        cache.providers.insert(
            "my-claude".into(),
            vec![crate::models::CachedModel {
                id: "claude-cached-only".into(),
                context_length: None,
                pricing: None,
            }],
        );
        assert_eq!(
            parse_provider_model_spec_with_cache(
                "claude-cached-only",
                &providers,
                Some(&cache),
                Some("ds")
            ),
            (Some("my-claude".into()), "claude-cached-only".into())
        );

        assert_eq!(normalize_cwd_str("/Users/wenl/"), "/Users/wenl");
        assert_eq!(normalize_cwd_str("/Users/wenl///"), "/Users/wenl");
        assert_eq!(normalize_cwd_str("/"), "/");
        assert_eq!(normalize_cwd_str(r"D:\luthics\"), r"D:\luthics");
        assert_eq!(normalize_cwd_str(r"C:\"), r"C:\");
    }

    #[test]
    fn acp_session_visibility_and_antigravity_telemetry_recovery() {
        let tmp = std::env::temp_dir().join(format!("anix-acp-tel-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sess_dir = tmp.join("s-acp-1");
        fs::create_dir_all(&sess_dir).unwrap();

        let mut meta = SessionMeta {
            id: "s-acp-1".into(),
            title: "[acp:agy] Demo".into(),
            cwd: tmp.clone(),
            created_at: "2026-12-07T00:00:00Z".into(),
            updated_at: "2026-12-07T00:00:00Z".into(),
            agent_path: tmp.join("default.agent"),
            model: None,
            provider: Some("acp:agy".into()),
            reasoning_effort: None,
            acp_profile: Some("agy".into()),
            acp_session_id: Some("conv-uuid-123".into()),
            acp_mode: None,
            import_source: None,
            external_session_id: None,
            last_context_tokens: None,
            last_context_max_tokens: None,
            reply_seq: 0,
            completion_seq: 0,
            read_seq: 0,
            manually_unread: false,
            last_preview: None,
            parent_session_id: None,
            parent_node: None,
            delegated_by: None,
            workspace_mode: None,
            worktree_branch: None,
            worktree_repo_root: None,
            workflow_run_id: None,
            workflow_step_key: None,
            remote_children: Vec::new(),
            visual_ui_spec_version: 0,
            injected_contexts: std::collections::BTreeMap::new(),
            active_wal: sess_dir.join("main.wal.jsonl"),
            active_leaf: None,
            approval_policy: ApprovalPolicy::Ask,
        };
        // Real ACP sessions have no WAL file yet must NOT be considered empty.
        assert!(!is_session_empty(&sess_dir, &meta));
        assert_eq!(effective_import_source(&meta), None);

        // Legacy imported sessions without `acp_profile` infer `import_source` from title prefix.
        meta.acp_profile = None;
        meta.acp_session_id = None;
        meta.title = "[agy] Old Import".into();
        assert_eq!(effective_import_source(&meta).as_deref(), Some("agy"));

        assert_eq!(
            split_agy_model_and_effort("gemini-4-neon-high"),
            ("gemini-4-neon".into(), Some("high".into()))
        );
        assert_eq!(
            split_agy_model_and_effort("claude-opus-4-6-thinking"),
            ("claude-opus-4-6-thinking".into(), None)
        );

        // Write mock Antigravity transcript.jsonl & acp-bridge.jsonl.
        let transcript_dir =
            tmp.join(".gemini/antigravity-cli/brain/conv-uuid-123/.system_generated/logs");
        fs::create_dir_all(&transcript_dir).unwrap();
        let transcript = [
            r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-07T03:07:50Z","content":"<USER_REQUEST>\nping\n</USER_REQUEST>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-07T03:07:55Z","model":"gemini-4-neon-high","input_tokens":7490,"cache_read_tokens":109738,"output_tokens":583,"content":"PONG"}"#,
        ]
        .join("\n");
        fs::write(transcript_dir.join("transcript.jsonl"), transcript).unwrap();

        let tel =
            inspect_acp_session_telemetry(&tmp, Some(&sess_dir), "agy", Some("conv-uuid-123"));
        assert_eq!(tel.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(tel.effort.as_deref(), Some("high"));
        assert_eq!(tel.turn_count, 1);
        let ctx = tel.context.expect("recovered context watermark");
        assert_eq!(ctx.tokens, 117_811);
        assert_eq!(ctx.max_tokens, 1_048_576);
        let usage = tel.usage.expect("recovered token usage");
        assert_eq!(usage.input_tokens, 117_228);
        assert_eq!(usage.cached_tokens, Some(109_738));
        assert_eq!(usage.output_tokens, 583);
        assert_eq!(tel.per_turn_models.len(), 1);
        assert_eq!(
            tel.per_turn_models[0].model.as_deref(),
            Some("gemini-4-neon")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builtin_default_agent_does_not_hardcode_max_turns_and_resume_matches_acp_profile() {
        // Q9: BUILTIN_DEFAULT_AGENT must NOT hardcode `max_turns: 40` so config.toml is respected.
        assert!(!BUILTIN_DEFAULT_AGENT.contains("max_turns:"));

        // Q10 & Q11: Verify find_session_for_acp filters by profile and matches acp_session_id.
        let tmp = std::env::temp_dir().join(format!("anix-resume-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("proj")).unwrap();
        fs::create_dir_all(tmp.join("data")).unwrap();
        let store = SessionStore {
            home_dir: tmp.clone(),
            sessions_dir: tmp.join("sessions"),
            data_dir: tmp.join("data"),
            runtime_dir: tmp.join("run"),
            config_agents_dir: tmp.join("agents"),
            cwd: tmp.join("proj"),
            project_slug: "proj-test".into(),
        };
        let agent = store.ensure_default_agent().unwrap();

        // Older ACP agy session
        let (d_acp, mut m_acp) = store
            .create_session(
                agent.clone(),
                None,
                Some("acp:agy".into()),
                ApprovalPolicy::Ask,
            )
            .unwrap();
        m_acp.acp_profile = Some("agy".into());
        m_acp.acp_session_id = Some("c6a68503-482d-4c80-8bab-110459d4a846".into());
        m_acp.updated_at = "2026-12-07T01:00:00Z".into();
        save_session_meta(&d_acp, &m_acp).unwrap();

        // Newer native anix session
        let (d_nat, mut m_nat) = store
            .create_session(agent, None, None, ApprovalPolicy::Ask)
            .unwrap();
        m_nat.updated_at = "2026-12-07T02:00:00Z".into();
        m_nat.external_session_id = Some("ext-orig-999".into());
        fs::write(&m_nat.active_wal, "{\"type\":\"branch_base\",\"id\":1}\n").unwrap();
        save_session_meta(&d_nat, &m_nat).unwrap();

        // `--acp agy -r` (`latest`) must find the ACP session, NOT the newer native session!
        let (_, found_acp) = store.find_session_for_acp("latest", Some("agy")).unwrap();
        assert_eq!(found_acp.id, m_acp.id);

        // `-r c6a68503` must match `acp_session_id` prefix!
        let (_, found_by_uuid) = store.find_session("c6a68503").unwrap();
        assert_eq!(found_by_uuid.id, m_acp.id);

        // Deduplication helpers locate both imported and ACP sessions.
        assert_eq!(
            store.find_imported_session("ext-orig-999").unwrap().1.id,
            m_nat.id
        );
        assert_eq!(
            store
                .find_acp_session("agy", "c6a68503-482d-4c80-8bab-110459d4a846")
                .unwrap()
                .1
                .id,
            m_acp.id
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_session_matches_newly_materialized_empty_session_across_projects() {
        let tmp = env::temp_dir().join(format!("anix-empty-find-{}", Uuid::new_v4().simple()));
        let sessions_dir = tmp.join("sessions");
        let tui_store = SessionStore {
            home_dir: tmp.clone(),
            sessions_dir: sessions_dir.clone(),
            data_dir: tmp.join("data"),
            runtime_dir: tmp.join("run"),
            config_agents_dir: tmp.join("agents"),
            cwd: tmp.join("proj-tui"),
            project_slug: "proj-tui-1111".into(),
        };
        let daemon_store = SessionStore {
            home_dir: tmp.clone(),
            sessions_dir,
            data_dir: tmp.join("data"),
            runtime_dir: tmp.join("run"),
            config_agents_dir: tmp.join("agents"),
            cwd: tmp.join("proj-daemon"),
            project_slug: "proj-daemon-2222".into(),
        };
        fs::create_dir_all(&tui_store.data_dir).unwrap();
        let agent = tui_store.ensure_default_agent().unwrap();

        // TUI drafts and materializes a brand-new session with 0 WAL turns yet.
        let (dir, meta) = tui_store.draft_session(agent, None, None, ApprovalPolicy::Ask);
        tui_store.materialize_session(&dir, &meta).unwrap();

        // Picker listings continue hiding empty abandoned sessions.
        assert!(tui_store.list_sessions().is_empty());
        assert!(daemon_store.list_all_sessions().is_empty());
        assert!(daemon_store.find_session("latest").is_none());

        // Explicit ID lookup MUST find the freshly materialized session even from a daemon with
        // a different project cwd/slug!
        let (found_dir, found_meta) = daemon_store
            .find_session(&meta.id)
            .expect("daemon must find newly materialized TUI session");
        assert_eq!(found_dir, dir);
        assert_eq!(found_meta.id, meta.id);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn session_summary_cache_invalidates_on_meta_change_and_skips_open_dirs() {
        let tmp = env::temp_dir().join(format!("anix-cache-test-{}", Uuid::new_v4().simple()));
        let store = SessionStore {
            home_dir: tmp.clone(),
            sessions_dir: tmp.join("sessions"),
            data_dir: tmp.join("data"),
            runtime_dir: tmp.join("run"),
            config_agents_dir: tmp.join("agents"),
            cwd: tmp.join("proj"),
            project_slug: "proj-cache".into(),
        };
        fs::create_dir_all(&store.data_dir).unwrap();
        let agent = store.ensure_default_agent().unwrap();
        let (dir, mut meta) = store.draft_session(agent, None, None, ApprovalPolicy::Ask);
        meta.title = "Initial Title".into();
        meta.acp_profile = Some("codex".into());
        meta.acp_session_id = Some("sess-cache-1".into());
        store.materialize_session(&dir, &meta).unwrap();

        let first = store.list_all_sessions();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].meta.title, "Initial Title");

        // Skipping open dirs omits `dir` without reading disk.
        let mut skip = HashSet::new();
        skip.insert(dir.clone());
        assert!(store.list_all_sessions_skip_dirs(&skip).is_empty());

        // Updating `meta.json` invalidates the stat-based cache entry immediately.
        meta.title = "Updated Title Longer".into();
        save_session_meta(&dir, &meta).unwrap();
        let second = store.list_all_sessions();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].meta.title, "Updated Title Longer");

        let _ = fs::remove_dir_all(&tmp);
    }
}
