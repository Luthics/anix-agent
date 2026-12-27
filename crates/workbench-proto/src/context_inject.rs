//! Unified Session-Level Incremental Context Injection (`<anix-ctx>` & `<anix-ref>`).
//!
//! Every dynamic/on-demand model context in Anix shares one isomorphic mechanism:
//! - `core:anix-platform` (`on_acp_start`): brief Anix Workbench / Hive / PeerStore / Plugin guide
//!   injected once on the first turn of an ACP root human session.
//! - `core:visual-ui` (`on_toggle`): Anix Live UI (`:::ui`) protocol spec.
//! - `plugin:<id>` (`on_mention`): POSIX plugin's `SKILL.md` injected once on the first `@<prefix>`
//!   mention in a session, plus per-turn `<anix-ref>` record snapshots.
//! - `skill:<name>` (`on_mention`): installed Skill `SKILL.md` injected once on the first
//!   `@skill:<name>` or `@<name>` mention in a session.
//!
//! All injected envelopes are silently prepended ONLY to the model-bound prompt payload and
//! stripped uniformly by [`strip_anix_injected_prefixes`] during WAL replay, session titles,
//! usage telemetry, and ACP `session/load`.

use std::collections::BTreeMap;

/// Current version of the built-in ACP platform orientation block.
pub const ANIX_PLATFORM_CTX_ID: &str = "core:anix-platform";
pub const ANIX_PLATFORM_CTX_VERSION: &str = "5";
/// Incremental catalog of installed actionable POSIX plugins (`core:anix-plugins`).
pub const ANIX_PLUGINS_CTX_ID: &str = "core:anix-plugins";

/// Compact Anix platform orientation injected once into ACP root sessions.
pub const ANIX_PLATFORM_CTX_PROMPT: &str = r#"You are running inside the Anix Workbench host (`anix-agent`), a POSIX-native multi-machine agent platform:
- Hive Mesh: inspect/run across connected peers via `anix-agent hive status|find|exec|send` and `anix-agent session [--node <peer>] list|read|send|create|ask`.
- Delegation & Cross-Bot Collaboration: prefer `anix` MCP `delegate` for long-running or coding sub-tasks (independent persistent sessions with cross-node execution and restart auto-resume); contact Bots across the cluster via MCP `send(id="bot:<id>")` / `list_agents` or `anix-agent bot send <id>`.
- Non-Blocking Async User Input: use MCP `request_user_input_async(title, prompt, choices)` or CLI `anix-agent session ask --title "<short>" [--choice "A"] "<question>"` to pin a persistent `ask_user` card in chat and return immediately without blocking.
- Peer-Equal Synced Store (offline-first LWW JSON store synced peer-to-peer over Hive): `anix-agent store namespaces|list|get|put|delete|policy|sync`.
- POSIX Plugins: directory-based extensions discovered via `anix-agent plugin ls|info <id>` and invoked via `anix-agent plugin run <id> [args...]`.
- Durable Workflows: `anix-agent wf ls|run|status|resume`.
- Always-On Bots & Triggers: `anix-agent bot ls|info|send|wake|schedule|timers|ask|propose|requests|notify` and `anix-agent trigger ls|add|rm|enable|disable`."#;

const CTX_OPEN_PREFIX: &str = "<anix-ctx";
const CTX_CLOSE_TAG: &str = "</anix-ctx>";
const REF_OPEN_PREFIX: &str = "<anix-ref";
const REF_CLOSE_TAG: &str = "</anix-ref>";
const LEGACY_UI_OPEN_PREFIX: &str = "<anix-ui-spec";
const LEGACY_UI_CLOSE_TAG: &str = "</anix-ui-spec>";

/// Deterministic 64-bit FNV-1a hex digest for versioned content-based incremental injection.
pub fn context_content_hash(content: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in content.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn escape_attr(val: &str) -> String {
    val.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Format an incremental `<anix-ctx id="..." v="...">...</anix-ctx>` block if `id` is not yet
/// recorded at `version` in `injected`. Updates `injected` in place when emitting.
pub fn apply_incremental_context(
    injected: &mut BTreeMap<String, String>,
    id: &str,
    version: &str,
    body: &str,
) -> Option<String> {
    let clean_body = body.trim();
    if clean_body.is_empty() {
        return None;
    }
    if injected.get(id).map(String::as_str) == Some(version) {
        return None;
    }
    injected.insert(id.to_owned(), version.to_owned());
    Some(format!(
        "<anix-ctx id=\"{}\" v=\"{}\">\n{}\n</anix-ctx>",
        escape_attr(id),
        escape_attr(version),
        clean_body
    ))
}

/// Format a per-turn `<anix-ref id="...">...</anix-ref>` context attachment block.
pub fn format_context_ref(ref_id: &str, body: &str) -> String {
    format!(
        "<anix-ref id=\"{}\">\n{}\n</anix-ref>",
        escape_attr(ref_id),
        body.trim()
    )
}

/// Prepend zero or more context blocks ahead of a model-bound prompt payload.
pub fn prepend_context_blocks(blocks: &[String], payload: &str) -> String {
    let non_empty: Vec<&str> = blocks
        .iter()
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return payload.to_owned();
    }
    format!("{}\n\n{payload}", non_empty.join("\n\n"))
}

/// Extract deduplicated `@mention` tokens from free-form text while ignoring fenced code blocks,
/// inline backtick spans, and email addresses (`foo@bar.com`).
pub fn extract_at_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_fence = false;
    let mut in_inline_code = false;

    while i < len {
        // Toggle fenced code blocks (` ``` ` at start of line or after newline).
        if !in_inline_code && bytes[i..].starts_with(b"```") {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if !in_fence && bytes[i] == b'`' {
            in_inline_code = !in_inline_code;
            i += 1;
            continue;
        }
        if in_fence || in_inline_code {
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
            continue;
        }

        if bytes[i] == b'@' {
            let preceded_by_boundary = if i == 0 {
                true
            } else {
                let prev_char = text[..i].chars().next_back().unwrap_or(' ');
                // Reject ASCII email/user handles (`foo@bar.com`), allow whitespace, punctuation, or CJK text.
                !prev_char.is_ascii_alphanumeric() && !matches!(prev_char, '_' | '.' | '+' | '-')
            };
            if preceded_by_boundary {
                let start = i + 1;
                let mut end = start;
                while end < len {
                    let ch = text[end..].chars().next().unwrap();
                    let allowed =
                        ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | ':');
                    if !allowed {
                        break;
                    }
                    end += ch.len_utf8();
                }
                let clean = text[start..end].trim_end_matches(['.', ':']);
                if !clean.is_empty() && clean.len() <= 160 && seen.insert(clean.to_owned()) {
                    out.push(clean.to_owned());
                }
                i = end;
                continue;
            }
        }

        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    out
}

fn try_strip_one_tag<'a>(trimmed: &'a str, open_prefix: &str, close_tag: &str) -> Option<&'a str> {
    if !trimmed.starts_with(open_prefix) {
        return None;
    }
    let after_prefix = &trimmed[open_prefix.len()..];
    let next_ok = after_prefix
        .chars()
        .next()
        .is_some_and(|c| c == '>' || c.is_ascii_whitespace());
    if !next_ok {
        return None;
    }
    let open_end = trimmed.find('>')?;
    let after_open = &trimmed[open_end + 1..];
    let close_pos = after_open.find(close_tag)?;
    Some(&after_open[close_pos + close_tag.len()..])
}

/// Strip any leading daemon-injected `<anix-ctx>`, `<anix-ref>`, or legacy `<anix-ui-spec>`
/// blocks so replayed chat bubbles, titles, and WAL views match the original user prompt verbatim.
pub fn strip_anix_injected_prefixes(input: &str) -> String {
    let mut rest = input;
    let mut stripped = false;
    loop {
        let trimmed = rest.trim_start();
        if let Some(after) = try_strip_one_tag(trimmed, CTX_OPEN_PREFIX, CTX_CLOSE_TAG)
            .or_else(|| try_strip_one_tag(trimmed, REF_OPEN_PREFIX, REF_CLOSE_TAG))
            .or_else(|| try_strip_one_tag(trimmed, LEGACY_UI_OPEN_PREFIX, LEGACY_UI_CLOSE_TAG))
        {
            rest = after;
            stripped = true;
        } else {
            break;
        }
    }
    if stripped {
        rest.trim_start_matches(['\r', '\n']).to_owned()
    } else {
        input.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_context_injects_once_and_reinjects_on_version_change() {
        let mut state = BTreeMap::new();
        let b1 = apply_incremental_context(&mut state, "plugin:tech-tree", "v1", "Tech tree guide");
        assert!(
            b1.as_deref()
                .unwrap()
                .starts_with("<anix-ctx id=\"plugin:tech-tree\" v=\"v1\">")
        );
        assert!(
            apply_incremental_context(&mut state, "plugin:tech-tree", "v1", "Tech tree guide")
                .is_none()
        );

        let b2 = apply_incremental_context(&mut state, "plugin:tech-tree", "v2", "Updated guide");
        assert!(b2.as_deref().unwrap().contains("v=\"v2\""));
    }

    #[test]
    fn extract_mentions_handles_cjk_punctuation_and_ignores_code_and_emails() {
        let prompt = "请用 @skill:zhihu 和 @tree:anix/live-ui，顺便看 @tree。\n\
                      Ignore user@example.com and `中文模型 @tree:ignored` and:\n\
                      ```text\n这里是中文模型输出 @skill:fenced\n```";
        assert_eq!(
            extract_at_mentions(prompt),
            vec!["skill:zhihu", "tree:anix/live-ui", "tree"]
        );
    }

    #[test]
    fn strip_anix_injected_prefixes_removes_mixed_ctx_ref_and_legacy_ui_tags() {
        let mut injected = BTreeMap::new();
        let c1 = apply_incremental_context(&mut injected, "core:anix-platform", "1", "Platform")
            .unwrap();
        let c2 =
            apply_incremental_context(&mut injected, "plugin:tech-tree", "abc", "Guide").unwrap();
        let r1 = format_context_ref("tree:anix/live-ui", "{\"title\":\"Live UI\"}");
        let legacy = "<anix-ui-spec v=\"3\">spec</anix-ui-spec>".to_owned();
        let full = prepend_context_blocks(&[legacy, c1, c2, r1], "帮我点亮 @tree:anix/live-ui");
        assert_eq!(
            strip_anix_injected_prefixes(&full),
            "帮我点亮 @tree:anix/live-ui"
        );
    }

    #[test]
    fn platform_context_v5_covers_native_delegate_and_first_class_bot_send() {
        assert_eq!(ANIX_PLATFORM_CTX_ID, "core:anix-platform");
        assert_eq!(ANIX_PLATFORM_CTX_VERSION, "5");
        assert!(ANIX_PLATFORM_CTX_PROMPT.contains("delegate"));
        assert!(ANIX_PLATFORM_CTX_PROMPT.contains("send(id=\"bot:<id>\")"));
        assert!(ANIX_PLATFORM_CTX_PROMPT.contains("anix-agent bot send <id>"));
    }
}
