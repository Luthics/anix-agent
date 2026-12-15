//! Import adapter for OpenAI Codex Desktop & CLI rollout transcripts
//! (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl[.zst]`,
//!  `~/.codex/archived_sessions/*.jsonl[.zst]`, and `~/.codex/session_index.jsonl`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::cache::{
    CachedTranscriptScan, LARGE_ZST_BACKFILL_BYTES, bytes_contains, scan_transcripts_cached,
};
use super::{
    ExternalSessionSummary, ImportAdapter, ImportSource, ImportedConversation, ImportedRole,
    ImportedTurn, coalesce_turns, cwd_matches, file_mtime_epoch_and_rfc3339, format_imported_tool,
    normalize_title, open_maybe_zstd_reader, parse_rfc3339_epoch, single_line_truncate,
    strip_windows_verbatim_prefix,
};

/// Upper bound on lines scanned during fast header-only fallback for giant (>4 MB) `.jsonl.zst`
/// rollouts before background exact backfill fills in the full turn count.
const MAX_FAST_HEADER_SCAN_LINES: usize = 260;

#[derive(Debug, Clone, Default)]
struct CodexIndexEntry {
    thread_name: Option<String>,
    updated_at: Option<String>,
}

fn load_codex_session_index(codex_dir: &Path) -> HashMap<String, CodexIndexEntry> {
    let mut map = HashMap::new();
    let Ok(f) = File::open(codex_dir.join("session_index.jsonl")) else {
        return map;
    };
    let reader = BufReader::new(f);
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(id) = v.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let thread_name = v
            .get("thread_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("Guardian review"))
            .map(ToOwned::to_owned);
        let updated_at = v
            .get("updated_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let entry = map
            .entry(id.to_owned())
            .or_insert_with(CodexIndexEntry::default);
        if thread_name.is_some() {
            entry.thread_name = thread_name;
        }
        if updated_at.is_some() {
            entry.updated_at = updated_at;
        }
    }
    map
}

fn find_codex_dir_for_rollout(path: &Path) -> Option<PathBuf> {
    for anc in path.ancestors() {
        if anc.join("session_index.jsonl").is_file() {
            return Some(anc.to_path_buf());
        }
    }
    None
}

fn is_codex_subagent_meta(payload: &Value) -> bool {
    if payload
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if let Some(src) = payload.get("source") {
        if let Some(obj) = src.as_object()
            && (obj.contains_key("subagent")
                || obj
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains("subagent")))
        {
            return true;
        }
        if let Some(s) = src.as_str()
            && s.to_ascii_lowercase().contains("subagent")
        {
            return true;
        }
    }
    false
}

fn is_codex_rollout_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
}

/// Resolve the Codex home directory (`$CODEX_HOME` or `<home>/.codex`).
pub fn resolve_codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
}

/// Locate a Codex rollout transcript file matching `thread_id` (active sessions preferred over archived).
pub fn find_codex_rollout_file(home: &Path, thread_id: &str) -> Option<PathBuf> {
    let tid = thread_id.trim();
    if tid.is_empty() || tid.contains('/') || tid.contains('\\') || tid.contains("..") {
        return None;
    }
    let codex_dir = resolve_codex_home(home);
    let mut files = Vec::new();
    collect_rollouts_recursive(&codex_dir.join("sessions"), 0, &mut files);
    collect_rollouts_recursive(&codex_dir.join("archived_sessions"), 0, &mut files);
    // Prefer uncompressed `.jsonl` over `.jsonl.zst`, and active over archived.
    let mut matches: Vec<PathBuf> = files
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.contains(tid))
        })
        .collect();
    matches.sort_by(|a, b| {
        let a_arch = a.components().any(|c| c.as_os_str() == "archived_sessions");
        let b_arch = b.components().any(|c| c.as_os_str() == "archived_sessions");
        let a_zst = a.extension().and_then(|s| s.to_str()) == Some("zst");
        let b_zst = b.extension().and_then(|s| s.to_str()) == Some("zst");
        a_arch.cmp(&b_arch).then_with(|| a_zst.cmp(&b_zst))
    });
    matches.into_iter().next()
}

#[derive(Debug, Default)]
pub struct CodexAdapter;

impl ImportAdapter for CodexAdapter {
    fn source(&self) -> ImportSource {
        ImportSource::Codex
    }

    fn can_parse(&self, path: &Path) -> bool {
        let Ok(reader) = open_maybe_zstd_reader(path) else {
            return false;
        };
        for line in reader.lines().take(20).flatten() {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if matches!(
                v.get("type").and_then(Value::as_str),
                Some("session_meta" | "response_item" | "turn_context")
            ) && v.get("payload").is_some()
            {
                return true;
            }
        }
        false
    }

    fn discover(&self, home: &Path, current_cwd: &Path) -> Vec<ExternalSessionSummary> {
        let codex_dir = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let index = load_codex_session_index(&codex_dir);
        let mut files = Vec::new();
        collect_rollouts_recursive(&codex_dir.join("sessions"), 0, &mut files);
        collect_rollouts_recursive(&codex_dir.join("archived_sessions"), 0, &mut files);

        // Prefer active sessions over archived, and uncompressed `.jsonl` over `.jsonl.zst`,
        // then newest mtime first so dedup keeps the freshest copy of each thread ID.
        files.sort_by(|a, b| {
            let a_arch = a.components().any(|c| c.as_os_str() == "archived_sessions");
            let b_arch = b.components().any(|c| c.as_os_str() == "archived_sessions");
            let a_zst = a.extension().and_then(|s| s.to_str()) == Some("zst");
            let b_zst = b.extension().and_then(|s| s.to_str()) == Some("zst");
            let a_mtime = fs::metadata(a).and_then(|m| m.modified()).ok();
            let b_mtime = fs::metadata(b).and_then(|m| m.modified()).ok();
            a_arch
                .cmp(&b_arch)
                .then_with(|| a_zst.cmp(&b_zst))
                .then_with(|| b_mtime.cmp(&a_mtime))
        });

        let scans = scan_transcripts_cached(
            home,
            ImportSource::Codex,
            &files,
            |path, stamp| {
                let is_large_zst = path.extension().and_then(|s| s.to_str()) == Some("zst")
                    && stamp.size > LARGE_ZST_BACKFILL_BYTES;
                scan_codex_file(path, is_large_zst)
            },
            Some(|path: &Path| scan_codex_file(path, false)),
        );

        let mut seen_ids = HashSet::new();
        let mut out = Vec::new();
        for (path, scan_opt) in files.into_iter().zip(scans) {
            let Some(scan) = scan_opt else {
                continue;
            };
            if !seen_ids.insert(scan.id.clone()) {
                continue;
            }
            out.push(build_codex_summary(&path, scan, current_cwd, &index));
        }
        out
    }

    fn load(&self, path: &Path) -> Result<ImportedConversation, String> {
        let reader =
            open_maybe_zstd_reader(path).map_err(|e| format!("open codex rollout failed: {e}"))?;

        let mut session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("codex-session")
            .to_owned();
        let mut original_cwd: Option<String> = None;
        let mut model: Option<String> = None;

        let mut items: Vec<(String, Value)> = Vec::new();
        for line_res in reader.lines() {
            let line = line_res.map_err(|e| format!("read codex rollout failed: {e}"))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let ts = v
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let Some(payload) = v.get("payload") else {
                continue;
            };
            match v.get("type").and_then(Value::as_str) {
                Some("session_meta") => {
                    if let Some(sid) = payload
                        .get("id")
                        .or_else(|| payload.get("session_id"))
                        .and_then(Value::as_str)
                        && !sid.is_empty()
                    {
                        session_id = sid.to_owned();
                    }
                    if original_cwd.is_none()
                        && let Some(c) = payload.get("cwd").and_then(Value::as_str)
                    {
                        let clean = strip_windows_verbatim_prefix(c).trim();
                        if !clean.is_empty() {
                            original_cwd = Some(clean.to_owned());
                        }
                    }
                }
                Some("turn_context") => {
                    if let Some(m) = payload.get("model").and_then(Value::as_str)
                        && !m.is_empty()
                    {
                        model = Some(m.to_owned());
                    }
                    if original_cwd.is_none()
                        && let Some(c) = payload.get("cwd").and_then(Value::as_str)
                    {
                        let clean = strip_windows_verbatim_prefix(c).trim();
                        if !clean.is_empty() {
                            original_cwd = Some(clean.to_owned());
                        }
                    }
                }
                Some("response_item") => {
                    items.push((ts, payload.clone()));
                }
                _ => {}
            }
        }

        // Pre-index tool outputs by `call_id` so function_call / custom_tool_call get outputs inline.
        let mut call_outputs: HashMap<String, String> = HashMap::new();
        for (_, pl) in &items {
            if matches!(
                pl.get("type").and_then(Value::as_str),
                Some("function_call_output" | "custom_tool_call_output")
            ) && let Some(cid) = pl.get("call_id").and_then(Value::as_str)
            {
                let out = match pl.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                call_outputs.insert(cid.to_owned(), out);
            }
        }

        let mut raw_turns: Vec<ImportedTurn> = Vec::new();
        let mut first_user_prompt: Option<String> = None;

        for (ts, pl) in &items {
            match pl.get("type").and_then(Value::as_str) {
                Some("message") => {
                    let role_str = pl.get("role").and_then(Value::as_str).unwrap_or("");
                    let text = extract_codex_content_text(pl.get("content"));
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match role_str {
                        "user" => {
                            if is_codex_injected_context(trimmed) {
                                continue;
                            }
                            if first_user_prompt.is_none() {
                                first_user_prompt = Some(trimmed.to_owned());
                            }
                            raw_turns.push(ImportedTurn {
                                role: ImportedRole::User,
                                ts: ts.clone(),
                                text: trimmed.to_owned(),
                                reasoning: None,
                                usage: None,
                            });
                        }
                        "assistant" => {
                            raw_turns.push(ImportedTurn {
                                role: ImportedRole::Assistant,
                                ts: ts.clone(),
                                text: trimmed.to_owned(),
                                reasoning: None,
                                usage: None,
                            });
                        }
                        _ => {}
                    }
                }
                Some("reasoning") => {
                    let summary = extract_codex_reasoning_summary(pl.get("summary"));
                    if !summary.is_empty() {
                        raw_turns.push(ImportedTurn {
                            role: ImportedRole::Assistant,
                            ts: ts.clone(),
                            text: String::new(),
                            reasoning: Some(summary),
                            usage: None,
                        });
                    }
                }
                Some("function_call" | "custom_tool_call") => {
                    let name = pl.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let args_raw = pl
                        .get("arguments")
                        .or_else(|| pl.get("input"))
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_default();
                    let args_preview = summarize_codex_args(&args_raw);
                    let out = pl
                        .get("call_id")
                        .and_then(Value::as_str)
                        .and_then(|cid| call_outputs.get(cid))
                        .map(String::as_str);
                    raw_turns.push(ImportedTurn {
                        role: ImportedRole::Assistant,
                        ts: ts.clone(),
                        text: format_imported_tool(name, &args_preview, out, false),
                        reasoning: None,
                        usage: None,
                    });
                }
                _ => {}
            }
        }

        let turns = coalesce_turns(raw_turns);
        if turns.is_empty() {
            return Err("no user/assistant messages found in Codex session".into());
        }
        let indexed_title = find_codex_dir_for_rollout(path)
            .map(|dir| load_codex_session_index(&dir))
            .and_then(|idx| idx.get(&session_id).and_then(|e| e.thread_name.clone()));
        let title = indexed_title
            .or_else(|| {
                first_user_prompt
                    .as_deref()
                    .map(|t| normalize_title(t, &session_id))
            })
            .unwrap_or_else(|| session_id.clone());

        Ok(ImportedConversation {
            source: ImportSource::Codex,
            original_id: session_id,
            title,
            original_cwd,
            model,
            turns,
        })
    }
}

fn collect_rollouts_recursive(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 5 || !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rollouts_recursive(&p, depth + 1, out);
        } else if p.is_file() && is_codex_rollout_file(&p) {
            out.push(p);
        }
    }
}

fn scan_codex_file(path: &Path, fast_header_only: bool) -> Option<CachedTranscriptScan> {
    let mut reader = open_maybe_zstd_reader(path).ok()?;
    let raw_stem = path.file_name()?.to_str()?;
    let mut id = raw_stem
        .strip_suffix(".jsonl.zst")
        .or_else(|| raw_stem.strip_suffix(".jsonl"))
        .unwrap_or(raw_stem)
        .to_owned();
    let mut cwd: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut model: Option<String> = None;
    let mut turns = 0usize;
    let mut truncated = false;

    let mut line_buf = Vec::with_capacity(64 * 1024);
    let mut line_idx = 0usize;
    let mut bytes_read = 0usize;

    loop {
        line_buf.clear();
        let n = match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        bytes_read = bytes_read.saturating_add(n);
        let cur_idx = line_idx;
        line_idx += 1;

        if fast_header_only
            && (cur_idx >= MAX_FAST_HEADER_SCAN_LINES
                || (bytes_read > 2 * 1024 * 1024 && cur_idx >= 5)
                || (cur_idx >= 60 && turns > 0 && cwd.is_some() && first_prompt.is_some()))
        {
            truncated = true;
            break;
        }

        let is_meta = bytes_contains(&line_buf, b"\"session_meta\"");
        let is_turn_ctx = !is_meta && bytes_contains(&line_buf, b"\"turn_context\"");
        let is_msg = !is_meta
            && !is_turn_ctx
            && bytes_contains(&line_buf, b"\"response_item\"")
            && bytes_contains(&line_buf, b"\"message\"");
        if !is_meta && !is_turn_ctx && !is_msg {
            continue;
        }

        // Guard against pathological multi-megabyte inline image/paste lines while still counting
        // genuine user/assistant message turns accurately.
        if line_buf.len() > 2 * 1024 * 1024 {
            if is_msg
                && (bytes_contains(&line_buf, b"\"role\":\"user\"")
                    || bytes_contains(&line_buf, b"\"role\":\"assistant\""))
            {
                turns += 1;
            }
            continue;
        }

        let Ok(v) = serde_json::from_slice::<Value>(&line_buf) else {
            continue;
        };
        if let Some(ts) = v.get("timestamp").and_then(Value::as_str) {
            last_ts = Some(ts.to_owned());
        }
        let Some(pl) = v.get("payload") else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if is_codex_subagent_meta(pl) {
                    return None;
                }
                if let Some(sid) = pl
                    .get("id")
                    .or_else(|| pl.get("session_id"))
                    .and_then(Value::as_str)
                    && !sid.is_empty()
                {
                    id = sid.to_owned();
                }
                if cwd.is_none()
                    && let Some(c) = pl.get("cwd").and_then(Value::as_str)
                {
                    let clean = strip_windows_verbatim_prefix(c).trim();
                    if !clean.is_empty() {
                        cwd = Some(clean.to_owned());
                    }
                }
            }
            Some("turn_context") => {
                if cwd.is_none()
                    && let Some(c) = pl.get("cwd").and_then(Value::as_str)
                {
                    let clean = strip_windows_verbatim_prefix(c).trim();
                    if !clean.is_empty() {
                        cwd = Some(clean.to_owned());
                    }
                }
                if let Some(m) = pl.get("model").and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    model = Some(m.trim().to_owned());
                }
            }
            Some("response_item") if pl.get("type").and_then(Value::as_str) == Some("message") => {
                match pl.get("role").and_then(Value::as_str) {
                    Some("user") => {
                        let text = extract_codex_content_text(pl.get("content"));
                        let trimmed = text.trim();
                        if !trimmed.is_empty() && !is_codex_injected_context(trimmed) {
                            turns += 1;
                            if first_prompt.is_none() {
                                first_prompt = Some(trimmed.to_owned());
                            }
                        }
                    }
                    Some("assistant") => {
                        let text = extract_codex_content_text(pl.get("content"));
                        if !text.trim().is_empty() {
                            turns += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }

        if fast_header_only && turns >= 1 && cwd.is_some() && model.is_some() {
            truncated = true;
            break;
        }
    }

    if turns == 0 {
        return None;
    }

    Some(CachedTranscriptScan {
        id,
        title: None,
        first_prompt,
        cwd,
        last_ts,
        last_time_ms: None,
        model,
        // Never emit a misleading partial `1` when we broke out early before EOF; background
        // backfill will replace `exact_turns = false` with the exact count.
        turn_count: if truncated { 0 } else { turns },
        exact_turns: !truncated,
    })
}

fn build_codex_summary(
    path: &Path,
    scan: CachedTranscriptScan,
    current_cwd: &Path,
    index: &HashMap<String, CodexIndexEntry>,
) -> ExternalSessionSummary {
    let idx_entry = index.get(&scan.id);
    let (mtime_epoch, mtime_rfc) = file_mtime_epoch_and_rfc3339(path);
    let is_zst = path.extension().and_then(|s| s.to_str()) == Some("zst");
    let (updated_epoch, updated_at) = if let Some(ts) =
        idx_entry.and_then(|e| e.updated_at.as_deref())
        && let Some(ep) = parse_rfc3339_epoch(ts)
    {
        // `session_index.jsonl` stores the authoritative Codex thread update timestamp,
        // unaffected by later archiving, `.zst` compression, or file copies.
        (ep, ts.to_owned())
    } else if let Some(ts) = scan.last_ts.as_deref()
        && let Some(ep) = parse_rfc3339_epoch(ts)
    {
        if is_zst || ep > mtime_epoch {
            (ep, ts.to_owned())
        } else {
            (mtime_epoch, mtime_rfc)
        }
    } else {
        (mtime_epoch, mtime_rfc)
    };
    let title = idx_entry
        .and_then(|e| e.thread_name.clone())
        .unwrap_or_else(|| {
            normalize_title(scan.first_prompt.as_deref().unwrap_or(&scan.id), &scan.id)
        });
    let matches = cwd_matches(scan.cwd.as_deref(), current_cwd);
    ExternalSessionSummary {
        source: ImportSource::Codex,
        id: scan.id,
        title,
        cwd: scan.cwd,
        updated_at,
        updated_epoch,
        model: scan.model,
        turn_count: scan.turn_count,
        path: path.to_path_buf(),
        matches_cwd: matches,
    }
}

fn extract_codex_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_codex_reasoning_summary(summary: Option<&Value>) -> String {
    match summary {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn summarize_codex_args(raw: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        for key in ["cmd", "command", "path", "file_path", "query", "input"] {
            if let Some(s) = v.get(key).and_then(Value::as_str) {
                return single_line_truncate(s, 140);
            }
        }
    }
    single_line_truncate(raw, 140)
}

fn is_codex_injected_context(trimmed: &str) -> bool {
    trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("# AGENTS.md instructions for ")
        || trimmed.starts_with("<INSTRUCTIONS>")
        || trimmed.starts_with("The following is the Codex agent history")
}
