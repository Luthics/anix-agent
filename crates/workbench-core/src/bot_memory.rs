//! 4-tier lossless Bot memory, pure-Rust `dag.jsonl` hierarchical summaries, and zero-C BM25-lite
//! recall engine (`memory_grep` / `memory_describe` / `memory_expand`).
//!
//! Architectural guarantees:
//! - Strictly pure-`std` Rust (zero SQLite / C / FFI dependencies; clean static cross-compilation).
//! - L1 archives (`messages.jsonl` and active + retired `timeline.jsonl`) are NEVER mutated by recall.
//! - Hard response budgets protect LLM context windows: `memory_grep <= 3 KB`,
//!   `memory_describe <= 2 KB`, `memory_expand <= 8 KB` with `next_seq` cursor pagination.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use workbench_proto::timeline::{TimelineItem, TimelineItemKind};
use workbench_proto::{now_rfc3339, now_unix_secs, unix_secs_to_rfc3339};

use crate::bots::{BotStore, validate_bot_id};
use crate::workbench::timeline::{TIMELINE_JOURNAL_FILE, read_timeline_journal_readonly};

pub const MEMORY_SOFT_BUDGET_BYTES: usize = 8 * 1024;
pub const MEMORY_HARD_CONTEXT_BYTES: usize = 16 * 1024;
pub const MAX_HANDOFF_CONTEXT_BYTES: usize = 2 * 1024;
pub const MAX_META_MEMORY_INDEX_BYTES: usize = 800;

pub const MEMORY_GREP_DEFAULT_LIMIT: usize = 8;
pub const MEMORY_GREP_MAX_LIMIT: usize = 20;
pub const MEMORY_GREP_MAX_OUTPUT_BYTES: usize = 3 * 1024;
pub const MEMORY_DESCRIBE_MAX_OUTPUT_BYTES: usize = 2 * 1024;
pub const MEMORY_EXPAND_MAX_BYTES: usize = 8 * 1024;

pub const PINNED_START_MARKER: &str = "<!-- PINNED:START -->";
pub const PINNED_END_MARKER: &str = "<!-- PINNED:END -->";

/// Append-only hierarchical summary node stored in `bots/<id>/dag.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDagNode {
    pub id: String,
    pub level: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq_start: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq_end: Option<u64>,
    pub ts_start: String,
    pub ts_end: String,
    pub title: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<String>,
}

/// Target scope for lossless memory recall (either a Bot with L1–L4 or a single non-Bot session).
#[derive(Debug, Clone)]
pub enum MemoryTarget<'a> {
    Bot {
        bot_id: &'a str,
    },
    SessionOnly {
        session_id: &'a str,
    },
}

/// Single ranked search hit returned by [`memory_grep`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryGrepHit {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    pub ts: String,
    pub score: f64,
    pub snippet: String,
}

/// Bounded response payload returned by [`memory_grep`] (`<= 3 KB`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryGrepResult {
    pub ok: bool,
    pub query: String,
    pub scope: String,
    pub total_candidates: usize,
    pub truncated: bool,
    pub hits: Vec<MemoryGrepHit>,
}

/// Bounded response payload returned by [`memory_describe`] (`<= 2 KB`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryDescribeResult {
    pub ok: bool,
    pub kind: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<MemoryDagNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<MemoryDagNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub truncated: bool,
}

/// Verbatim timeline entry returned by [`memory_expand`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryExpandItem {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    pub text: String,
}

/// Bounded verbatim slice returned by [`memory_expand`] (`<= 8 KB` with `next_seq` cursor).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryExpandResult {
    pub ok: bool,
    pub session_id: String,
    pub seq_start: u64,
    pub seq_end: u64,
    pub items: Vec<MemoryExpandItem>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_seq: Option<u64>,
}

pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn tail_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len().saturating_sub(max_bytes);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Format `MEMORY.md` for Tier-3 dynamic context injection without blind tail chopping:
/// - `<= 8 KB`: verbatim.
/// - `8 KB ..= 16 KB`: verbatim + gentle advisory to move detailed facts into `memory/<topic>.md`.
/// - `> 16 KB`: preserves the complete `<!-- PINNED:START -->...<!-- PINNED:END -->` anchor block
///   AND the newest tail of `MEMORY.md` (eliding stale middle prose first), plus an explicit
///   budget warning.
pub fn format_memory_md_for_context(memory_md: &str) -> String {
    let trimmed = memory_md.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() <= MEMORY_SOFT_BUDGET_BYTES {
        return format!("{trimmed}\n");
    }
    if trimmed.len() <= MEMORY_HARD_CONTEXT_BYTES {
        return format!(
            "{trimmed}\n\n[Note: MEMORY.md is {:.1} KB (soft budget 8 KB); split detailed topics into memory/<topic>.md.]\n",
            trimmed.len() as f64 / 1024.0
        );
    }

    let warning = format!(
        "\n[MEMORY BUDGET WARNING: MEMORY.md is {:.1} KB (hard limit 16 KB). Pinned anchors + newest tail preserved; middle sections elided. Move bulky details into memory/<topic>.md promptly.]\n",
        trimmed.len() as f64 / 1024.0
    );
    let elide_marker = "\n...[middle MEMORY.md sections elided; read file or call memory_grep]...\n\n";

    // Extract pinned block if present and valid.
    let pinned_range = trimmed.find(PINNED_START_MARKER).and_then(|start| {
        let after_start = start + PINNED_START_MARKER.len();
        trimmed[after_start..]
            .find(PINNED_END_MARKER)
            .map(|rel_end| (start, after_start + rel_end + PINNED_END_MARKER.len()))
    });

    let total_budget = MEMORY_HARD_CONTEXT_BYTES.saturating_sub(warning.len());
    let mut out = String::new();
    if let Some((p_start, p_end)) = pinned_range {
        let pinned_full = trimmed[p_start..p_end].trim();
        let pinned_keep = if pinned_full.len() > total_budget.saturating_sub(256) {
            truncate_utf8_bytes(pinned_full, total_budget.saturating_sub(256))
        } else {
            pinned_full
        };
        let remaining_after = trimmed[p_end..].trim();
        let tail_budget = total_budget
            .saturating_sub(pinned_keep.len())
            .saturating_sub(elide_marker.len());
        out.push_str(pinned_keep);
        if !remaining_after.is_empty() && tail_budget > 0 {
            if remaining_after.len() <= tail_budget {
                out.push_str("\n\n");
                out.push_str(remaining_after);
            } else {
                out.push_str(elide_marker);
                let tail_slice = tail_utf8_bytes(remaining_after, tail_budget);
                // Align to next newline if available so we do not start mid-line.
                let clean_tail = tail_slice
                    .find('\n')
                    .map(|idx| &tail_slice[idx + 1..])
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(tail_slice);
                out.push_str(clean_tail);
            }
        }
    } else {
        // No pinned block: keep compact header line (if `# ...`) + newest tail.
        let (head_line, body_rest) = match trimmed.split_once('\n') {
            Some((first, rest)) if first.trim_start().starts_with('#') && first.len() <= 160 => {
                (Some(first.trim()), rest.trim())
            }
            _ => (None, trimmed),
        };
        let head_cost = head_line.map_or(0, |h| h.len() + 1);
        let tail_budget = total_budget
            .saturating_sub(head_cost)
            .saturating_sub(elide_marker.len());
        if let Some(h) = head_line {
            out.push_str(h);
            out.push('\n');
        }
        out.push_str(elide_marker);
        let tail_slice = tail_utf8_bytes(body_rest, tail_budget);
        let clean_tail = tail_slice
            .find('\n')
            .map(|idx| &tail_slice[idx + 1..])
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(tail_slice);
        out.push_str(clean_tail);
    }
    out.push_str(&warning);
    out
}

/// Read all persisted nodes from `bots/<id>/dag.jsonl` in append order.
pub fn read_dag_nodes(store: &BotStore, bot_id: &str) -> Vec<MemoryDagNode> {
    let Ok(clean) = validate_bot_id(bot_id) else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(store.dag_path(&clean)) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| {
            let t = line.trim();
            if t.is_empty() {
                None
            } else {
                serde_json::from_str::<MemoryDagNode>(t).ok()
            }
        })
        .collect()
}

/// Append one [`MemoryDagNode`] line to `bots/<id>/dag.jsonl`.
pub fn append_dag_node(store: &BotStore, bot_id: &str, node: &MemoryDagNode) -> Result<(), String> {
    let clean = validate_bot_id(bot_id)?;
    let path = store.dag_path(&clean);
    if let Some(parent) = path.parent() {
        workbench_proto::ensure_dir_0700(parent)
            .map_err(|e| format!("failed creating bot dir for dag.jsonl: {e}"))?;
    }
    let mut line =
        serde_json::to_string(node).map_err(|e| format!("failed encoding dag node: {e}"))?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("failed opening dag.jsonl for `{clean}`: {e}"))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed appending dag.jsonl for `{clean}`: {e}"))?;
    Ok(())
}

pub fn default_sessions_dir() -> PathBuf {
    let xdg_data_root = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(workbench_proto::xdg_data_root)
        .unwrap_or_else(|| PathBuf::from(".local/share"));
    xdg_data_root.join("anix/sessions")
}

/// Locate `<sessions_dir>/<project_slug>/<session_id>/timeline.jsonl` read-only.
pub fn locate_session_timeline_path(sessions_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let clean = session_id.trim();
    if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
        return None;
    }
    let direct = sessions_dir.join(clean).join(TIMELINE_JOURNAL_FILE);
    if direct.is_file() {
        return Some(direct);
    }
    let projects = fs::read_dir(sessions_dir).ok()?;
    for entry in projects.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let candidate = p.join(clean).join(TIMELINE_JOURNAL_FILE);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// List `memory/*.md` filenames + first `#` heading (sorted alphabetically).
pub fn list_memory_topic_files(store: &BotStore, bot_id: &str) -> Vec<(String, PathBuf, String)> {
    let Ok(clean) = validate_bot_id(bot_id) else {
        return Vec::new();
    };
    let dir = store.memory_topics_dir(&clean);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.ends_with(".md") {
            continue;
        }
        let heading = fs::read_to_string(&path)
            .ok()
            .and_then(|content| {
                content.lines().find_map(|l| {
                    let t = l.trim();
                    if t.starts_with('#') {
                        Some(t.trim_start_matches('#').trim().to_owned())
                    } else if !t.is_empty() {
                        Some(t.to_owned())
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_default();
        let short_heading = truncate_utf8_bytes(&heading, 72).trim().to_owned();
        out.push((fname.to_owned(), path, short_heading));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Build the 0-LLM `< 800 B` meta-memory pointer index injected into Tier 3:
/// - Most recent 8 `dag.jsonl` retired session nodes (1-line title summary; never lists the
///   bot's currently active `session_id`).
/// - `memory/*.md` filenames and first heading.
pub fn build_meta_memory_index(store: &BotStore, bot_id: &str) -> String {
    let active_sid = store
        .load(bot_id)
        .ok()
        .and_then(|spec| spec.session_id)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let nodes: Vec<MemoryDagNode> = read_dag_nodes(store, bot_id)
        .into_iter()
        .filter(|n| match (&active_sid, n.session_id.as_deref()) {
            (Some(cur), Some(sid)) => sid != cur.as_str(),
            _ => true,
        })
        .collect();
    let topics = list_memory_topic_files(store, bot_id);
    if nodes.is_empty() && topics.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    if !nodes.is_empty() {
        out.push_str("Retired sessions (call `memory_grep` / `memory_describe` / `memory_expand` to recall):\n");
        let start = nodes.len().saturating_sub(8);
        for n in nodes[start..].iter().rev() {
            let day = n.ts_end.get(..10).unwrap_or(n.ts_end.as_str());
            let sid = n.session_id.as_deref().unwrap_or("-");
            let title = truncate_utf8_bytes(n.title.trim(), 68).replace('\n', " ");
            let line = format!("- `{}` ({day}, `{sid}`): {title}\n", n.id);
            if out.len() + line.len() > MAX_META_MEMORY_INDEX_BYTES.saturating_sub(140) {
                break;
            }
            out.push_str(&line);
        }
    }

    if !topics.is_empty() {
        let header = "Topic files (`memory/`):\n";
        if out.len() + header.len() < MAX_META_MEMORY_INDEX_BYTES {
            out.push_str(header);
            for (fname, _, heading) in &topics {
                let line = if heading.is_empty() {
                    format!("- `memory/{fname}`\n")
                } else {
                    format!("- `memory/{fname}`: {heading}\n")
                };
                if out.len() + line.len() > MAX_META_MEMORY_INDEX_BYTES {
                    break;
                }
                out.push_str(&line);
            }
        }
    }

    if out.len() > MAX_META_MEMORY_INDEX_BYTES {
        let cut = truncate_utf8_bytes(&out, MAX_META_MEMORY_INDEX_BYTES);
        cut.to_owned()
    } else {
        out
    }
}

/// 0-LLM deterministic extraction of a `dag.jsonl` leaf node (`level = 0`) for a retired session.
/// Idempotent: returns `Ok(None)` if a level-0 node for `session_id` already exists in `dag.jsonl`.
pub fn record_retired_session_dag_node(
    store: &BotStore,
    sessions_dir: &Path,
    bot_id: &str,
    session_id: &str,
    handoff_note: Option<&str>,
) -> Result<Option<MemoryDagNode>, String> {
    let clean_bot = validate_bot_id(bot_id)?;
    let clean_sid = session_id.trim();
    if clean_sid.is_empty() {
        return Ok(None);
    }
    let existing = read_dag_nodes(store, &clean_bot);
    if existing
        .iter()
        .any(|n| n.level == 0 && n.session_id.as_deref() == Some(clean_sid))
    {
        return Ok(None);
    }

    let timeline_items = locate_session_timeline_path(sessions_dir, clean_sid)
        .map(|p| read_timeline_journal_readonly(&p))
        .unwrap_or_default();

    let messages = store.list_messages(&clean_bot, 500);
    let sess_msgs: Vec<_> = messages
        .iter()
        .filter(|m| m.session_id.as_deref() == Some(clean_sid))
        .collect();

    let seq_start = timeline_items.first().map(|it| it.seq);
    let seq_end = timeline_items.last().map(|it| it.seq);
    let now_ts = now_rfc3339();
    let ts_start = timeline_items
        .first()
        .map(|it| it.ts.clone())
        .or_else(|| sess_msgs.first().map(|m| m.ts.clone()))
        .unwrap_or_else(|| now_ts.clone());
    let ts_end = timeline_items
        .last()
        .map(|it| it.ts.clone())
        .or_else(|| sess_msgs.last().map(|m| m.ts.clone()))
        .unwrap_or(now_ts);

    let mut highlights: Vec<String> = Vec::new();
    let mut first_human: Option<String> = None;
    let mut first_say: Option<String> = None;
    let mut corpus = String::new();

    for it in &timeline_items {
        match &it.kind {
            TimelineItemKind::UserMessage { text, origin, .. } => {
                let is_human = origin.as_ref().is_none_or(|o| o.is_human());
                let line = first_nonempty_line(text);
                if is_human && !line.is_empty() {
                    if first_human.is_none() {
                        first_human = Some(line.clone());
                    }
                    if highlights.len() < 4 {
                        highlights.push(format!("User: {}", truncate_utf8_bytes(&line, 90)));
                    }
                    corpus.push_str(&line);
                    corpus.push(' ');
                }
            }
            TimelineItemKind::BotSay { title, text, .. } => {
                let body = title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| format!("{t}: {}", first_nonempty_line(text)))
                    .unwrap_or_else(|| first_nonempty_line(text));
                if !body.is_empty() {
                    if first_say.is_none() {
                        first_say = Some(body.clone());
                    }
                    if highlights.len() < 5 {
                        highlights.push(format!("Bot: {}", truncate_utf8_bytes(&body, 90)));
                    }
                    corpus.push_str(&body);
                    corpus.push(' ');
                }
            }
            _ => {}
        }
    }

    if highlights.is_empty() {
        for m in sess_msgs.iter().take(4) {
            let line = first_nonempty_line(&m.text);
            if !line.is_empty() {
                if first_say.is_none() {
                    first_say = Some(line.clone());
                }
                highlights.push(format!("Bot: {}", truncate_utf8_bytes(&line, 90)));
                corpus.push_str(&line);
                corpus.push(' ');
            }
        }
    }

    let clean_note = handoff_note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref note) = clean_note {
        corpus.push_str(note);
        corpus.push(' ');
    }

    // Do not create empty noise nodes for zero-content sessions unless handoff_note was provided.
    if timeline_items.is_empty() && sess_msgs.is_empty() && clean_note.is_none() {
        return Ok(None);
    }

    let raw_title = clean_note
        .clone()
        .or(first_human)
        .or(first_say)
        .unwrap_or_else(|| format!("Session {clean_sid}"));
    let title = truncate_utf8_bytes(raw_title.trim(), 100)
        .replace('\n', " ")
        .trim()
        .to_owned();

    let mut summary = highlights.join(" | ");
    if let Some(ref note) = clean_note
        && !summary.contains(note.as_str())
    {
        if !summary.is_empty() {
            summary.push_str(" | ");
        }
        summary.push_str(&format!("Handoff: {note}"));
    }
    if summary.is_empty() {
        summary = title.clone();
    }
    let summary = truncate_utf8_bytes(&summary, 320).trim().to_owned();

    // Tag with any matching `memory/<topic>.md` stems.
    let corpus_lower = corpus.to_ascii_lowercase();
    let mut topics = Vec::new();
    for (fname, _, _) in list_memory_topic_files(store, &clean_bot) {
        let stem = fname.trim_end_matches(".md");
        if stem.len() >= 2 && corpus_lower.contains(&stem.to_ascii_lowercase()) {
            topics.push(stem.to_owned());
        }
    }

    let node = MemoryDagNode {
        id: format!("dag_{}", &Uuid::new_v4().simple().to_string()[..12]),
        level: 0,
        parent_id: None,
        session_id: Some(clean_sid.to_owned()),
        seq_start,
        seq_end,
        ts_start,
        ts_end,
        title,
        summary,
        topics,
    };
    append_dag_node(store, &clean_bot, &node)?;
    Ok(Some(node))
}

fn first_nonempty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
    )
}

/// Pure-Rust bilingual tokenizer: lowercase ASCII alphanumeric words + CJK character bigrams
/// (falling back to unigrams for 1-char CJK runs) for zero-dependency BM25-lite ranking.
pub fn tokenize_for_bm25(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            if buf.len() >= 2 {
                out.push(std::mem::take(buf));
            } else {
                buf.clear();
            }
        }
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.len() == 1 {
            out.push(buf[0].to_string());
        } else if buf.len() > 1 {
            for win in buf.windows(2) {
                let mut s = String::with_capacity(8);
                s.push(win[0]);
                s.push(win[1]);
                out.push(s);
            }
        }
        buf.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut tokens);
            ascii_buf.push(ch.to_ascii_lowercase());
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);
    tokens
}

struct SearchDoc {
    source: String,
    node_id: Option<String>,
    session_id: Option<String>,
    seq: Option<u64>,
    ts: String,
    ts_unix: i64,
    text: String,
}

fn parse_ts_unix_approx(ts: &str) -> i64 {
    // Parse RFC3339 prefix `YYYY-MM-DD` (and optional `THH:MM:SS`) without pulling heavy date crates.
    let bytes = ts.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return 0;
    }
    let y: i64 = ts[0..4].parse().unwrap_or(1970);
    let m: i64 = ts[5..7].parse().unwrap_or(1);
    let d: i64 = ts[8..10].parse().unwrap_or(1);
    let (hh, mm, ss) = if bytes.len() >= 19 && (bytes[10] == b'T' || bytes[10] == b' ') {
        (
            ts[11..13].parse::<i64>().unwrap_or(0),
            ts[14..16].parse::<i64>().unwrap_or(0),
            ts[17..19].parse::<i64>().unwrap_or(0),
        )
    } else {
        (0, 0, 0)
    };
    // Howard Hinnant civil-from-days inverse (UTC).
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + hh * 3600 + mm * 60 + ss
}

fn file_mtime_unix(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(now_unix_secs)
}

fn collect_markdown_sections(
    path: &Path,
    source_label: &str,
    out: &mut Vec<SearchDoc>,
) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let mtime = file_mtime_unix(path);
    let ts = unix_secs_to_rfc3339(mtime);

    let mut cur_heading = String::new();
    let mut cur_buf = String::new();
    let mut sec_idx = 0usize;

    let flush = |heading: &str,
                 buf: &mut String,
                 idx: &mut usize,
                 out: &mut Vec<SearchDoc>| {
        let body = buf.trim();
        if body.is_empty() && heading.is_empty() {
            buf.clear();
            return;
        }
        let combined = if heading.is_empty() {
            body.to_owned()
        } else if body.is_empty() {
            heading.to_owned()
        } else {
            format!("{heading}\n{body}")
        };
        *idx += 1;
        out.push(SearchDoc {
            source: source_label.to_owned(),
            node_id: Some(format!("sec-{idx}")),
            session_id: None,
            seq: None,
            ts: ts.clone(),
            ts_unix: mtime,
            text: combined,
        });
        buf.clear();
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("## ") || trimmed.starts_with("### ") || trimmed.starts_with("# ") {
            flush(&cur_heading, &mut cur_buf, &mut sec_idx, out);
            cur_heading = trimmed.to_owned();
        } else {
            if !cur_buf.is_empty() {
                cur_buf.push('\n');
            }
            cur_buf.push_str(line);
            if cur_buf.len() >= 1200 {
                flush(&cur_heading, &mut cur_buf, &mut sec_idx, out);
            }
        }
    }
    flush(&cur_heading, &mut cur_buf, &mut sec_idx, out);
}

fn collect_timeline_high_snr_docs(
    sessions_dir: &Path,
    session_id: &str,
    out: &mut Vec<SearchDoc>,
) {
    let Some(path) = locate_session_timeline_path(sessions_dir, session_id) else {
        return;
    };
    let items = read_timeline_journal_readonly(&path);
    for item in items {
        let text = match &item.kind {
            TimelineItemKind::UserMessage { text, .. } => {
                if text.trim().is_empty() {
                    continue;
                }
                format!("User: {}", truncate_utf8_bytes(text.trim(), 1200))
            }
            TimelineItemKind::AssistantMessage { text, .. } => {
                if text.trim().is_empty() {
                    continue;
                }
                format!("Assistant: {}", truncate_utf8_bytes(text.trim(), 1200))
            }
            TimelineItemKind::BotSay { title, text, .. } => {
                let mut s = String::from("BotSay");
                if let Some(t) = title.as_deref().filter(|t| !t.trim().is_empty()) {
                    s.push_str(&format!(" ({t})"));
                }
                s.push_str(": ");
                s.push_str(truncate_utf8_bytes(text.trim(), 1200));
                s
            }
            TimelineItemKind::BotRollover {
                from_session_id,
                note,
            } => {
                format!(
                    "Rollover from {from_session_id}: {}",
                    note.as_deref().unwrap_or("")
                )
            }
            // High-SNR tool slice ONLY: tool name + command/path summary, skipping giant stdout.
            TimelineItemKind::ToolCall {
                name,
                cmd,
                exit_code,
                ..
            } => {
                let cmd_line = first_nonempty_line(cmd);
                if cmd_line.is_empty() {
                    continue;
                }
                format!(
                    "Tool `{name}`{}: {}",
                    exit_code.map(|c| format!(" (exit={c})")).unwrap_or_default(),
                    truncate_utf8_bytes(&cmd_line, 240)
                )
            }
            _ => continue,
        };
        let ts_unix = parse_ts_unix_approx(&item.ts);
        out.push(SearchDoc {
            source: "timeline".to_owned(),
            node_id: None,
            session_id: Some(session_id.to_owned()),
            seq: Some(item.seq),
            ts: item.ts,
            ts_unix,
            text,
        });
    }
}

fn build_best_snippet(text: &str, query_tokens: &[String], max_bytes: usize) -> String {
    let clean = text.replace('\r', "");
    if clean.len() <= max_bytes {
        return clean.trim().to_owned();
    }
    let lower = clean.to_lowercase();
    let best_pos = query_tokens
        .iter()
        .filter_map(|tok| lower.find(tok.as_str()))
        .min()
        .unwrap_or(0);

    // Map byte offset safely back to `clean` (ASCII/CJK lowercasing keeps char order; clamp safely).
    let raw_start = best_pos.saturating_sub(max_bytes / 3).min(clean.len());
    let mut start = raw_start;
    while start > 0 && !clean.is_char_boundary(start) {
        start -= 1;
    }
    let slice = truncate_utf8_bytes(&clean[start..], max_bytes);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(slice.trim());
    if start + slice.len() < clean.len() {
        out.push('…');
    }
    out
}

/// Pure-Rust zero-C lossless memory search across L1–L4 (`<= 3 KB` output budget).
pub fn memory_grep(
    store: &BotStore,
    sessions_dir: &Path,
    target: MemoryTarget<'_>,
    query: &str,
    scope: Option<&str>,
    days: Option<u64>,
    limit: Option<usize>,
) -> Result<MemoryGrepResult, String> {
    let clean_query = query.trim();
    if clean_query.is_empty() {
        return Err("memory_grep `query` must not be empty".to_owned());
    }
    let scope_norm = scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("all")
        .to_ascii_lowercase();
    let max_hits = limit
        .unwrap_or(MEMORY_GREP_DEFAULT_LIMIT)
        .clamp(1, MEMORY_GREP_MAX_LIMIT);

    let include_memory = matches!(scope_norm.as_str(), "all" | "memory");
    let include_notes = matches!(scope_norm.as_str(), "all" | "notes");
    let include_dag = matches!(scope_norm.as_str(), "all" | "dag");
    let include_goals = matches!(scope_norm.as_str(), "all" | "goals");
    let include_messages = matches!(scope_norm.as_str(), "all" | "messages");
    let include_timeline = matches!(scope_norm.as_str(), "all" | "timeline");

    let mut docs: Vec<SearchDoc> = Vec::new();
    match target {
        MemoryTarget::Bot { bot_id } => {
            let clean_bot = validate_bot_id(bot_id)?;
            let spec = store.load(&clean_bot)?;

            if include_memory {
                let mem_path = store.memory_path(&clean_bot);
                if mem_path.is_file() {
                    collect_markdown_sections(&mem_path, "MEMORY.md", &mut docs);
                }
                let handoff = store.handoff_path(&clean_bot);
                if handoff.is_file() {
                    collect_markdown_sections(&handoff, "HANDOFF.md", &mut docs);
                }
                for (fname, path, _) in list_memory_topic_files(store, &clean_bot) {
                    collect_markdown_sections(&path, &format!("memory/{fname}"), &mut docs);
                }
            }

            if include_notes
                && let Ok(entries) = fs::read_dir(store.notes_dir(&clean_bot))
            {
                let mut note_files: Vec<(String, PathBuf)> = entries
                    .flatten()
                    .filter_map(|e| {
                        let p = e.path();
                        let name = p.file_name()?.to_str()?.to_owned();
                        (p.is_file() && name.ends_with(".md")).then_some((name, p))
                    })
                    .collect();
                note_files.sort_by(|a, b| b.0.cmp(&a.0));
                for (fname, path) in note_files.into_iter().take(60) {
                    collect_markdown_sections(&path, &format!("notes/{fname}"), &mut docs);
                }
            }

            if include_dag {
                for node in read_dag_nodes(store, &clean_bot) {
                    let ts_unix = parse_ts_unix_approx(&node.ts_end);
                    docs.push(SearchDoc {
                        source: "dag".to_owned(),
                        node_id: Some(node.id),
                        session_id: node.session_id,
                        seq: node.seq_start,
                        ts: node.ts_end,
                        ts_unix,
                        text: format!(
                            "{}\n{}\n{}",
                            node.title,
                            node.summary,
                            node.topics.join(" ")
                        ),
                    });
                }
            }

            if include_goals {
                for g in store.list_goals(&clean_bot, false) {
                    let ts = unix_secs_to_rfc3339(g.updated_at_unix);
                    docs.push(SearchDoc {
                        source: "goals".to_owned(),
                        node_id: Some(g.id),
                        session_id: None,
                        seq: None,
                        ts,
                        ts_unix: g.updated_at_unix,
                        text: format!(
                            "[{}] {} | {} | {}",
                            g.status.as_str(),
                            g.title,
                            g.desired_state,
                            g.note
                        ),
                    });
                }
            }

            if include_messages {
                for m in store.list_messages(&clean_bot, 500) {
                    let title_part = m.title.as_deref().unwrap_or("");
                    docs.push(SearchDoc {
                        source: "messages".to_owned(),
                        node_id: Some(m.id),
                        session_id: m.session_id,
                        seq: None,
                        ts: m.ts,
                        ts_unix: m.created_at_unix,
                        text: if title_part.is_empty() {
                            m.text
                        } else {
                            format!("{title_part}\n{}", m.text)
                        },
                    });
                }
            }

            if include_timeline {
                let mut sids: Vec<String> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                if let Some(ref cur) = spec.session_id
                    && seen.insert(cur.clone())
                {
                    sids.push(cur.clone());
                }
                for prev in spec.previous_session_ids.iter().rev() {
                    if seen.insert(prev.clone()) {
                        sids.push(prev.clone());
                    }
                }
                for node in read_dag_nodes(store, &clean_bot).into_iter().rev() {
                    if let Some(sid) = node.session_id
                        && seen.insert(sid.clone())
                    {
                        sids.push(sid);
                    }
                }
                for sid in sids {
                    collect_timeline_high_snr_docs(sessions_dir, &sid, &mut docs);
                }
            }
        }
        MemoryTarget::SessionOnly { session_id } => {
            if include_timeline || scope_norm == "all" {
                collect_timeline_high_snr_docs(sessions_dir, session_id, &mut docs);
            }
        }
    }

    let now = now_unix_secs();
    if let Some(max_days) = days
        && max_days > 0
    {
        let cutoff = now.saturating_sub((max_days as i64).saturating_mul(86_400));
        docs.retain(|d| d.ts_unix == 0 || d.ts_unix >= cutoff);
    }

    let mut query_tokens = tokenize_for_bm25(clean_query);
    if query_tokens.is_empty() {
        query_tokens.push(clean_query.to_lowercase());
    }
    let query_unique: BTreeSet<String> = query_tokens.iter().cloned().collect();
    let query_lower = clean_query.to_lowercase();

    // Tokenize all docs and compute corpus DF + average document length for BM25-lite.
    let doc_tokens: Vec<Vec<String>> = docs.iter().map(|d| tokenize_for_bm25(&d.text)).collect();
    let n_docs = docs.len().max(1) as f64;
    let avg_dl = (doc_tokens.iter().map(|t| t.len()).sum::<usize>() as f64 / n_docs).max(1.0);

    let mut df: HashMap<String, usize> = HashMap::new();
    for toks in &doc_tokens {
        let mut seen = HashSet::new();
        for t in toks {
            if query_unique.contains(t) && seen.insert(t.as_str()) {
                *df.entry(t.clone()).or_insert(0) += 1;
            }
        }
    }

    const K1: f64 = 1.2;
    const B: f64 = 0.75;

    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (idx, (doc, toks)) in docs.iter().zip(doc_tokens.iter()).enumerate() {
        let dl = toks.len().max(1) as f64;
        let mut tf_map: HashMap<&str, usize> = HashMap::new();
        for t in toks {
            if query_unique.contains(t) {
                *tf_map.entry(t.as_str()).or_insert(0) += 1;
            }
        }
        let mut bm25 = 0.0f64;
        for qt in &query_unique {
            if let Some(&tf) = tf_map.get(qt.as_str()) {
                let df_t = *df.get(qt).unwrap_or(&0) as f64;
                let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln().max(0.1);
                let tf_f = tf as f64;
                bm25 += idf * ((tf_f * (K1 + 1.0)) / (tf_f + K1 * (1.0 - B + B * dl / avg_dl)));
            }
        }
        // Substring boost for exact phrase / short identifier matches (e.g. commit hashes, port numbers).
        let exact_phrase = doc.text.to_lowercase().contains(&query_lower);
        if bm25 <= 0.0 && !exact_phrase {
            continue;
        }
        if exact_phrase {
            bm25 += 1.5;
        }
        // Gentle recency decay multiplier (0.75..=1.0).
        let age_days = if doc.ts_unix > 0 {
            ((now - doc.ts_unix).max(0) as f64) / 86_400.0
        } else {
            30.0
        };
        let recency = 0.75 + 0.25 / (1.0 + age_days / 30.0);
        scored.push((bm25 * recency, idx));
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| docs[b.1].ts_unix.cmp(&docs[a.1].ts_unix))
    });

    let total_candidates = scored.len();
    let mut hits = Vec::new();
    let mut used_bytes = 220usize; // envelope JSON overhead
    let mut truncated = false;

    for (score, idx) in scored.into_iter().take(max_hits) {
        let doc = &docs[idx];
        let remaining = MEMORY_GREP_MAX_OUTPUT_BYTES.saturating_sub(used_bytes);
        if remaining < 120 {
            truncated = true;
            break;
        }
        let snippet_budget = remaining.saturating_sub(96).clamp(80, 360);
        let snippet = build_best_snippet(&doc.text, &query_tokens, snippet_budget);
        let hit = MemoryGrepHit {
            source: doc.source.clone(),
            node_id: doc.node_id.clone(),
            session_id: doc.session_id.clone(),
            seq: doc.seq,
            ts: doc.ts.clone(),
            score: (score * 1000.0).round() / 1000.0,
            snippet,
        };
        let est_bytes = serde_json::to_string(&hit).map(|s| s.len() + 2).unwrap_or(200);
        if used_bytes + est_bytes > MEMORY_GREP_MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        used_bytes += est_bytes;
        hits.push(hit);
    }
    if total_candidates > hits.len() {
        truncated = true;
    }

    Ok(MemoryGrepResult {
        ok: true,
        query: clean_query.to_owned(),
        scope: scope_norm,
        total_candidates,
        truncated,
        hits,
    })
}

fn validate_memory_topic_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw
        .trim()
        .strip_prefix("memory/")
        .unwrap_or(raw.trim());
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(format!("invalid memory topic target `{raw}`"));
    }
    let with_ext = if trimmed.ends_with(".md") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.md")
    };
    if !with_ext
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid memory topic filename `{raw}`"));
    }
    Ok(with_ext)
}

/// Inspect a `dag.jsonl` node (including children & seq range) OR a `memory/<topic>.md` outline
/// (`<= 2 KB` hard cap).
pub fn memory_describe(
    store: &BotStore,
    bot_id: &str,
    target: &str,
) -> Result<MemoryDescribeResult, String> {
    let clean_bot = validate_bot_id(bot_id)?;
    let _ = store.load(&clean_bot)?;
    let needle = target.trim();
    if needle.is_empty() {
        return Err("memory_describe `target` must not be empty".to_owned());
    }

    // 1. Check `dag.jsonl` node ID first (or overview when target == "dag").
    let nodes = read_dag_nodes(store, &clean_bot);
    if needle.eq_ignore_ascii_case("dag") {
        let mut children: Vec<MemoryDagNode> = nodes.into_iter().rev().take(12).collect();
        let mut truncated = false;
        while serde_json::to_string(&children).map(|s| s.len()).unwrap_or(0)
            > MEMORY_DESCRIBE_MAX_OUTPUT_BYTES.saturating_sub(256)
            && !children.is_empty()
        {
            children.pop();
            truncated = true;
        }
        return Ok(MemoryDescribeResult {
            ok: true,
            kind: "dag_overview".to_owned(),
            target: "dag".to_owned(),
            node: None,
            children,
            headings: Vec::new(),
            bytes: None,
            preview: None,
            truncated,
        });
    }

    if let Some(found) = nodes.iter().find(|n| n.id == needle).cloned() {
        let mut children: Vec<MemoryDagNode> = nodes
            .into_iter()
            .filter(|n| n.parent_id.as_deref() == Some(needle))
            .collect();
        let mut truncated = false;
        while serde_json::to_string(&children).map(|s| s.len()).unwrap_or(0)
            > MEMORY_DESCRIBE_MAX_OUTPUT_BYTES.saturating_sub(640)
            && !children.is_empty()
        {
            children.pop();
            truncated = true;
        }
        return Ok(MemoryDescribeResult {
            ok: true,
            kind: "dag_node".to_owned(),
            target: found.id.clone(),
            node: Some(found),
            children,
            headings: Vec::new(),
            bytes: None,
            preview: None,
            truncated,
        });
    }

    // 2. Otherwise inspect `memory/<topic>.md` outline.
    let fname = validate_memory_topic_filename(needle)?;
    let path = store.memory_topics_dir(&clean_bot).join(&fname);
    if !path.is_file() {
        return Err(format!(
            "target `{needle}` not found in dag.jsonl or memory/ for bot `{clean_bot}`"
        ));
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("failed reading memory/{fname}: {e}"))?;
    let total_bytes = raw.len();
    let mut headings: Vec<String> = Vec::new();
    let mut headings_bytes = 0usize;
    let mut truncated = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            let h = truncate_utf8_bytes(t, 120).to_owned();
            if headings_bytes + h.len() > 1100 {
                truncated = true;
                break;
            }
            headings_bytes += h.len() + 4;
            headings.push(h);
        }
    }
    let preview_budget = MEMORY_DESCRIBE_MAX_OUTPUT_BYTES
        .saturating_sub(headings_bytes)
        .saturating_sub(360)
        .min(700);
    let preview_raw = truncate_utf8_bytes(raw.trim(), preview_budget);
    if preview_raw.len() < raw.trim().len() {
        truncated = true;
    }

    Ok(MemoryDescribeResult {
        ok: true,
        kind: "topic_file".to_owned(),
        target: format!("memory/{fname}"),
        node: None,
        children: Vec::new(),
        headings,
        bytes: Some(total_bytes),
        preview: Some(preview_raw.to_owned()),
        truncated,
    })
}

fn format_expand_item(item: &TimelineItem) -> (String, String) {
    match &item.kind {
        TimelineItemKind::UserMessage { text, .. } => ("user_message".to_owned(), text.clone()),
        TimelineItemKind::AssistantMessage { text, .. } => {
            ("assistant_message".to_owned(), text.clone())
        }
        TimelineItemKind::BotSay { title, text, .. } => {
            let body = match title.as_deref().filter(|t| !t.trim().is_empty()) {
                Some(t) => format!("[{t}] {text}"),
                None => text.clone(),
            };
            ("bot_say".to_owned(), body)
        }
        TimelineItemKind::BotRollover {
            from_session_id,
            note,
        } => (
            "bot_rollover".to_owned(),
            format!(
                "rollover from {from_session_id}: {}",
                note.as_deref().unwrap_or("")
            ),
        ),
        TimelineItemKind::ToolCall {
            name,
            cmd,
            output,
            exit_code,
            ..
        } => {
            let mut s = format!(
                "{name}{}: {}",
                exit_code.map(|c| format!(" (exit={c})")).unwrap_or_default(),
                cmd
            );
            if let Some(out) = output.as_deref().filter(|o| !o.trim().is_empty()) {
                s.push_str("\noutput: ");
                s.push_str(truncate_utf8_bytes(out.trim(), 800));
            }
            ("tool_call".to_owned(), s)
        }
        TimelineItemKind::Notice { text, .. } => ("notice".to_owned(), text.clone()),
        TimelineItemKind::Reasoning { text, .. } => (
            "reasoning".to_owned(),
            truncate_utf8_bytes(text.trim(), 600).to_owned(),
        ),
        other => (
            "other".to_owned(),
            serde_json::to_string(other).unwrap_or_default(),
        ),
    }
}

/// Lossless verbatim expansion of `[seq_start..=seq_end]` from an authorized session's
/// `timeline.jsonl`, hard-capped at `<= 8 KB` with `next_seq` cursor pagination.
pub fn memory_expand(
    store: &BotStore,
    sessions_dir: &Path,
    target: MemoryTarget<'_>,
    session_id: &str,
    seq_start: u64,
    seq_end: u64,
    max_chars: Option<usize>,
) -> Result<MemoryExpandResult, String> {
    let clean_sid = session_id.trim();
    if clean_sid.is_empty() {
        return Err("memory_expand `session_id` must not be empty".to_owned());
    }
    if seq_end < seq_start {
        return Err("memory_expand `seq_end` must be >= `seq_start`".to_owned());
    }

    // Strict ownership verification: caller can ONLY expand sessions it owns!
    match target {
        MemoryTarget::Bot { bot_id } => {
            let clean_bot = validate_bot_id(bot_id)?;
            let spec = store.load(&clean_bot)?;
            let owned = spec.session_id.as_deref() == Some(clean_sid)
                || spec.previous_session_ids.iter().any(|s| s == clean_sid)
                || read_dag_nodes(store, &clean_bot)
                    .iter()
                    .any(|n| n.session_id.as_deref() == Some(clean_sid));
            if !owned {
                return Err(format!(
                    "session `{clean_sid}` does not belong to bot `{clean_bot}`"
                ));
            }
        }
        MemoryTarget::SessionOnly {
            session_id: allowed_sid,
        } => {
            if allowed_sid != clean_sid {
                return Err(format!(
                    "session `{clean_sid}` is outside the authorized session scope"
                ));
            }
        }
    }

    let path = locate_session_timeline_path(sessions_dir, clean_sid)
        .ok_or_else(|| format!("timeline.jsonl not found for session `{clean_sid}`"))?;
    let all_items = read_timeline_journal_readonly(&path);
    let budget = max_chars
        .unwrap_or(MEMORY_EXPAND_MAX_BYTES)
        .clamp(256, MEMORY_EXPAND_MAX_BYTES);

    let mut out_items = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    let mut next_seq: Option<u64> = None;

    for item in all_items {
        if item.seq < seq_start || item.seq > seq_end {
            continue;
        }
        let (kind, mut text) = format_expand_item(&item);
        let entry_overhead = kind.len() + item.ts.len() + 48;
        if used + entry_overhead >= budget {
            truncated = true;
            next_seq = Some(item.seq);
            break;
        }
        let rem_for_text = budget - used - entry_overhead;
        if text.len() > rem_for_text {
            if out_items.is_empty() {
                text = format!("{}…", truncate_utf8_bytes(&text, rem_for_text.saturating_sub(4)));
                out_items.push(MemoryExpandItem {
                    seq: item.seq,
                    ts: item.ts,
                    kind,
                    text,
                });
                truncated = true;
                next_seq = item.seq.checked_add(1).filter(|&n| n <= seq_end);
                break;
            } else {
                truncated = true;
                next_seq = Some(item.seq);
                break;
            }
        }
        used += entry_overhead + text.len();
        out_items.push(MemoryExpandItem {
            seq: item.seq,
            ts: item.ts,
            kind,
            text,
        });
    }

    Ok(MemoryExpandResult {
        ok: true,
        session_id: clean_sid.to_owned(),
        seq_start,
        seq_end,
        items: out_items,
        truncated,
        next_seq,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::BotSpec;
    use workbench_proto::timeline::TimelinePatch;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "anix-bot-mem-test-{tag}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_sample_timeline(sessions_dir: &Path, sid: &str, items: Vec<TimelineItem>) {
        let sdir = sessions_dir.join("proj").join(sid);
        fs::create_dir_all(&sdir).unwrap();
        let patch = TimelinePatch::Reset {
            seq: items.last().map(|i| i.seq).unwrap_or(0),
            items,
        };
        let mut line = serde_json::to_string(&patch).unwrap();
        line.push('\n');
        fs::write(sdir.join(TIMELINE_JOURNAL_FILE), line).unwrap();
    }

    #[test]
    fn memory_md_context_formatter_preserves_pinned_anchor_and_newest_tail() {
        // <= 8KB unchanged
        let small = "# Bot Memory\n\nShort fact.";
        assert_eq!(format_memory_md_for_context(small), format!("{small}\n"));

        // 8KB..16KB retains full text + soft note
        let medium = format!("# Bot Memory\n\n{}", "A".repeat(10 * 1024));
        let med_out = format_memory_md_for_context(&medium);
        assert!(med_out.contains(&"A".repeat(10 * 1024)));
        assert!(med_out.contains("soft budget 8 KB"));

        // > 16KB preserves FULL pinned block + newest tail, eliding stale middle!
        let pinned = format!(
            "{PINNED_START_MARKER}\n- CRITICAL_RULE_NEVER_DROP\n- API_ENDPOINT=100.64.0.3:55499\n{PINNED_END_MARKER}"
        );
        let stale_middle = format!("\n## Old Log\n{}", "STALE_MIDDLE_ENTRY\n".repeat(1200));
        let newest_tail = "\n## Latest Decision\n- NEWEST_TAIL_FACT_2026_12_30\n";
        let huge = format!("# Memory\n\n{pinned}{stale_middle}{newest_tail}");
        assert!(huge.len() > MEMORY_HARD_CONTEXT_BYTES);

        let out = format_memory_md_for_context(&huge);
        assert!(out.len() <= MEMORY_HARD_CONTEXT_BYTES + 256);
        assert!(out.contains("CRITICAL_RULE_NEVER_DROP"));
        assert!(out.contains("API_ENDPOINT=100.64.0.3:55499"));
        assert!(out.contains("NEWEST_TAIL_FACT_2026_12_30"));
        assert!(out.contains("MEMORY BUDGET WARNING"));
    }

    #[test]
    fn memory_grep_describe_expand_bilingual_bm25_and_hard_caps() {
        let root = temp_root("recall");
        let store = BotStore::open(root.join("bots"));
        let sessions_dir = root.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let mut spec = BotSpec::new("ops-v2", "Ops v2").unwrap();
        spec.session_id = Some("s-active".to_owned());
        spec.previous_session_ids = vec!["s-retired".to_owned()];
        store.save(&spec).unwrap();

        // Populate L2 note, L3 topic, and L1 retired timeline with Chinese + English facts.
        fs::write(
            store.memory_topics_dir("ops-v2").join("feishu-auth.md"),
            "# 飞书审批鉴权说明\n\n## 租户配置\n飞书审批回调需要校验签名密钥 `feishu_sig_9921`。\n\n## 限流策略\n每分钟最多 60 次请求。\n",
        )
        .unwrap();
        fs::write(
            store.notes_dir("ops-v2").join("2026-12-30.md"),
            "# Scratchpad\nPort 55499 proxy pool latency check.\n",
        )
        .unwrap();

        let retired_items = vec![
            TimelineItem {
                id: "i1".to_owned(),
                seq: 1,
                ts: "2026-12-29T10:00:00Z".to_owned(),
                kind: TimelineItemKind::UserMessage {
                    worker_id: "main".to_owned(),
                    text: "请确认飞书审批回调签名密钥".to_owned(),
                    origin: None,
                    steering: false,
                    media: Vec::new(),
                    sender: None,
                },
            },
            TimelineItem {
                id: "i2".to_owned(),
                seq: 2,
                ts: "2026-12-29T10:01:00Z".to_owned(),
                kind: TimelineItemKind::BotSay {
                    title: Some("密钥核验".to_owned()),
                    text: format!("已核验签名密钥 feishu_sig_9921，{}", "详细日志".repeat(300)),
                    level: Some("ambient".to_owned()),
                    goal_id: None,
                    message_id: "bm_1".to_owned(),
                    sender: None,
                },
            },
            TimelineItem {
                id: "i3".to_owned(),
                seq: 3,
                ts: "2026-12-29T10:02:00Z".to_owned(),
                kind: TimelineItemKind::AssistantMessage {
                    worker_id: "main".to_owned(),
                    text: "Final archived note about proxy pool 55499.".to_owned(),
                    streaming: false,
                    model: None,
                    provider: None,
                    input_tokens: None,
                    output_tokens: None,
                },
            },
        ];
        write_sample_timeline(&sessions_dir, "s-retired", retired_items);

        // 0-LLM rollover DAG node creation + idempotency.
        let dag1 = record_retired_session_dag_node(
            &store,
            &sessions_dir,
            "ops-v2",
            "s-retired",
            Some("Verified feishu signature key"),
        )
        .unwrap()
        .expect("dag node created");
        assert_eq!(dag1.seq_start, Some(1));
        assert_eq!(dag1.seq_end, Some(3));
        assert!(
            record_retired_session_dag_node(&store, &sessions_dir, "ops-v2", "s-retired", None)
                .unwrap()
                .is_none(),
            "duplicate rollover DAG node must be idempotent"
        );

        // Meta-memory index stays < 800 B and mentions both retired session & topic file,
        // while always excluding any node whose `session_id` equals the active `spec.session_id`.
        let mut active_node = dag1.clone();
        active_node.id = "dag_active_guard".to_owned();
        active_node.session_id = Some("s-active".to_owned());
        append_dag_node(&store, "ops-v2", &active_node).unwrap();
        let meta_idx = build_meta_memory_index(&store, "ops-v2");
        assert!(meta_idx.len() <= MAX_META_MEMORY_INDEX_BYTES);
        assert!(meta_idx.contains(&dag1.id));
        assert!(
            !meta_idx.contains("dag_active_guard") && !meta_idx.contains("s-active"),
            "build_meta_memory_index must never list active session_id under Retired sessions"
        );
        assert!(meta_idx.contains("memory/feishu-auth.md"));

        // Chinese BM25 recall hits both L3 topic & L1 timeline & stays <= 3 KB!
        let grep_zh = memory_grep(
            &store,
            &sessions_dir,
            MemoryTarget::Bot { bot_id: "ops-v2" },
            "飞书审批 签名密钥",
            None,
            None,
            None,
        )
        .unwrap();
        assert!(!grep_zh.hits.is_empty());
        assert!(grep_zh.hits.iter().any(|h| h.source == "memory/feishu-auth.md"));
        assert!(grep_zh.hits.iter().any(|h| h.source == "timeline" && h.session_id.as_deref() == Some("s-retired")));
        let grep_bytes = serde_json::to_string(&grep_zh).unwrap().len();
        assert!(grep_bytes <= MEMORY_GREP_MAX_OUTPUT_BYTES + 128, "grep_bytes={grep_bytes}");

        // Describe DAG node & topic file + path traversal rejection.
        let desc_dag = memory_describe(&store, "ops-v2", &dag1.id).unwrap();
        assert_eq!(desc_dag.kind, "dag_node");
        assert_eq!(desc_dag.node.as_ref().unwrap().session_id.as_deref(), Some("s-retired"));

        let desc_topic = memory_describe(&store, "ops-v2", "feishu-auth").unwrap();
        assert_eq!(desc_topic.kind, "topic_file");
        assert!(desc_topic.headings.iter().any(|h| h.contains("租户配置")));
        assert!(memory_describe(&store, "ops-v2", "../bot.toml").is_err());

        // Verbatim expand with tight budget returns `next_seq` cursor & enforces ownership!
        let exp = memory_expand(
            &store,
            &sessions_dir,
            MemoryTarget::Bot { bot_id: "ops-v2" },
            "s-retired",
            1,
            3,
            Some(400),
        )
        .unwrap();
        assert!(exp.truncated);
        assert!(exp.next_seq.is_some());
        assert!(
            memory_expand(
                &store,
                &sessions_dir,
                MemoryTarget::Bot { bot_id: "ops-v2" },
                "s-unrelated-secret",
                1,
                3,
                None,
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }
}
