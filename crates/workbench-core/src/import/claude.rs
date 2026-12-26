//! Import adapter for Claude Code JSONL transcripts (`~/.claude/projects/<proj>/<uuid>.jsonl`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::cache::{CachedTranscriptScan, bytes_contains, scan_transcripts_cached};
use super::{
    ExternalSessionSummary, ImportAdapter, ImportSource, ImportedConversation, ImportedRole,
    ImportedTurn, coalesce_turns, cwd_matches, file_mtime_epoch_and_rfc3339, format_imported_tool,
    normalize_title, parse_rfc3339_epoch, single_line_truncate,
};

#[derive(Debug, Default)]
pub struct ClaudeCodeAdapter;

/// Locate a Claude Code JSONL transcript by `session_id` under `<home>/.claude/projects/`.
pub fn find_claude_transcript(home: &Path, session_id: &str) -> Option<std::path::PathBuf> {
    let sid = session_id.trim();
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return None;
    }
    let projects_dir = home.join(".claude/projects");
    let target = format!("{sid}.jsonl");
    let rd = fs::read_dir(&projects_dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path().join(&target);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

impl ImportAdapter for ClaudeCodeAdapter {
    fn source(&self) -> ImportSource {
        ImportSource::Claude
    }

    fn can_parse(&self, path: &Path) -> bool {
        let Ok(f) = File::open(path) else {
            return false;
        };
        let reader = BufReader::new(f);
        for line in reader.lines().take(25).flatten() {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("sessionId").is_some()
                && (v.get("parentUuid").is_some()
                    || matches!(
                        v.get("type").and_then(Value::as_str),
                        Some(
                            "permission-mode"
                                | "file-history-snapshot"
                                | "last-prompt"
                                | "ai-title"
                                | "cost-state"
                        )
                    ))
            {
                return true;
            }
        }
        false
    }

    fn discover(&self, home: &Path, current_cwd: &Path) -> Vec<ExternalSessionSummary> {
        let projects_dir = home.join(".claude/projects");
        let Ok(proj_entries) = fs::read_dir(&projects_dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = Vec::new();
        for proj in proj_entries.flatten() {
            let pdir = proj.path();
            if !pdir.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&pdir) else {
                continue;
            };
            for f in entries.flatten() {
                let path = f.path();
                if path.extension().and_then(|s| s.to_str()) == Some("jsonl") && path.is_file() {
                    files.push(path);
                }
            }
        }
        let scans = scan_transcripts_cached(
            home,
            ImportSource::Claude,
            &files,
            |path, _| scan_claude_file(path),
            None::<fn(&Path) -> Option<CachedTranscriptScan>>,
        );
        files
            .into_iter()
            .zip(scans)
            .filter_map(|(path, scan_opt)| {
                let scan = scan_opt?;
                let (mtime_epoch, mtime_rfc) = file_mtime_epoch_and_rfc3339(&path);
                let (updated_epoch, updated_at) = match scan.last_ts {
                    Some(ts) => {
                        let ep = parse_rfc3339_epoch(&ts).unwrap_or(mtime_epoch);
                        (ep, ts)
                    }
                    None => (mtime_epoch, mtime_rfc),
                };
                let final_title = normalize_title(
                    scan.title
                        .as_deref()
                        .or(scan.first_prompt.as_deref())
                        .unwrap_or(&scan.id),
                    &scan.id,
                );
                let matches = cwd_matches(scan.cwd.as_deref(), current_cwd);
                Some(ExternalSessionSummary {
                    source: ImportSource::Claude,
                    id: scan.id,
                    title: final_title,
                    cwd: scan.cwd,
                    updated_at,
                    updated_epoch,
                    model: scan.model,
                    turn_count: scan.turn_count,
                    path,
                    matches_cwd: matches,
                })
            })
            .collect()
    }

    fn load(&self, path: &Path) -> Result<ImportedConversation, String> {
        let f = File::open(path).map_err(|e| format!("open claude transcript failed: {e}"))?;
        let reader = BufReader::new(f);

        let mut session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("claude-session")
            .to_owned();
        let mut title_hint: Option<String> = None;
        let mut original_cwd: Option<String> = None;
        let mut model: Option<String> = None;

        // Collect all non-sidechain user/assistant records in file order.
        let mut records: Vec<Value> = Vec::new();
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(sid) = v.get("sessionId").and_then(Value::as_str)
                && !sid.is_empty()
            {
                session_id = sid.to_owned();
            }
            if original_cwd.is_none()
                && let Some(c) = v.get("cwd").and_then(Value::as_str)
                && !c.is_empty()
            {
                original_cwd = Some(c.to_owned());
            }
            match v.get("type").and_then(Value::as_str) {
                Some("ai-title") => {
                    if let Some(t) = v.get("aiTitle").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        title_hint = Some(t.trim().to_owned());
                    }
                }
                Some("user" | "assistant") => {
                    if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if model.is_none()
                        && let Some(m) = v
                            .get("message")
                            .and_then(|m| m.get("model"))
                            .and_then(Value::as_str)
                    {
                        model = Some(m.to_owned());
                    }
                    records.push(v);
                }
                _ => {}
            }
        }

        // Reconstruct active branch lineage from the latest record via `uuid` -> `parentUuid`
        // (falls back to chronological order when records lack `uuid`).
        let lineage = select_claude_lineage(records);

        // Pre-index tool_result outputs by `tool_use_id` so every tool_use gets its result inline.
        let mut tool_results: HashMap<String, (String, bool)> = HashMap::new();
        for rec in &lineage {
            if rec.get("type").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if let Some(blocks) = rec
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result")
                        && let Some(tid) = b.get("tool_use_id").and_then(Value::as_str)
                    {
                        let text = extract_claude_tool_result_text(b.get("content"));
                        let is_err = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        tool_results.insert(tid.to_owned(), (text, is_err));
                    }
                }
            }
        }

        let mut raw_turns: Vec<ImportedTurn> = Vec::new();
        let mut first_user_prompt: Option<String> = None;

        for rec in &lineage {
            let rec_type = rec.get("type").and_then(Value::as_str).unwrap_or("");
            let ts = rec
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let Some(msg) = rec.get("message") else {
                continue;
            };

            if rec_type == "user" {
                if rec.get("isMeta").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let text = extract_claude_user_text(msg.get("content"));
                let cleaned = text.trim();
                if cleaned.is_empty() || is_claude_internal_wrapper(cleaned) {
                    continue;
                }
                if first_user_prompt.is_none() {
                    first_user_prompt = Some(cleaned.to_owned());
                }
                raw_turns.push(ImportedTurn {
                    role: ImportedRole::User,
                    ts,
                    text: cleaned.to_owned(),
                    reasoning: None,
                    usage: None,
                });
            } else if rec_type == "assistant" {
                let mut text_parts: Vec<String> = Vec::new();
                let mut reasoning_parts: Vec<String> = Vec::new();

                match msg.get("content") {
                    Some(Value::String(s)) if !s.trim().is_empty() => {
                        text_parts.push(s.trim().to_owned());
                    }
                    Some(Value::Array(blocks)) => {
                        for b in blocks {
                            match b.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = b.get("text").and_then(Value::as_str)
                                        && !t.trim().is_empty()
                                    {
                                        text_parts.push(t.trim().to_owned());
                                    }
                                }
                                Some("thinking") => {
                                    if let Some(t) = b.get("thinking").and_then(Value::as_str)
                                        && !t.trim().is_empty()
                                    {
                                        reasoning_parts.push(t.trim().to_owned());
                                    }
                                }
                                Some("tool_use") => {
                                    let name =
                                        b.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let args = summarize_claude_tool_input(b.get("input"));
                                    let (out, is_err) = b
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .and_then(|id| tool_results.get(id))
                                        .map(|(o, e)| (Some(o.as_str()), *e))
                                        .unwrap_or((None, false));
                                    text_parts.push(format_imported_tool(name, &args, out, is_err));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }

                if !text_parts.is_empty() || !reasoning_parts.is_empty() {
                    raw_turns.push(ImportedTurn {
                        role: ImportedRole::Assistant,
                        ts,
                        text: text_parts.join("\n\n"),
                        reasoning: if reasoning_parts.is_empty() {
                            None
                        } else {
                            Some(reasoning_parts.join("\n\n"))
                        },
                        usage: None,
                    });
                }
            }
        }

        let turns = coalesce_turns(raw_turns);
        if turns.is_empty() {
            return Err("no user/assistant messages found in Claude Code session".into());
        }
        let title = title_hint
            .as_deref()
            .or(first_user_prompt.as_deref())
            .map(|t| normalize_title(t, &session_id))
            .unwrap_or_else(|| session_id.clone());

        Ok(ImportedConversation {
            source: ImportSource::Claude,
            original_id: session_id,
            title,
            original_cwd,
            model,
            turns,
        })
    }
}

fn select_claude_lineage(records: Vec<Value>) -> Vec<Value> {
    if records.is_empty() {
        return records;
    }
    let has_uuids = records
        .iter()
        .any(|r| r.get("uuid").and_then(Value::as_str).is_some());
    if !has_uuids {
        return records;
    }

    let mut by_uuid: HashMap<String, usize> = HashMap::with_capacity(records.len());
    for (idx, r) in records.iter().enumerate() {
        if let Some(u) = r.get("uuid").and_then(Value::as_str) {
            by_uuid.insert(u.to_owned(), idx);
        }
    }

    // Walk backwards from the last record having a `uuid`.
    let Some(mut cur_idx) = records
        .iter()
        .rposition(|r| r.get("uuid").and_then(Value::as_str).is_some())
    else {
        return records;
    };

    let mut chain_indices: Vec<usize> = Vec::new();
    let mut visited = HashSet::new();
    while visited.insert(cur_idx) {
        chain_indices.push(cur_idx);
        let parent = records[cur_idx]
            .get("parentUuid")
            .and_then(Value::as_str)
            .and_then(|pu| by_uuid.get(pu).copied());
        match parent {
            Some(pidx) => cur_idx = pidx,
            None => break,
        }
    }
    chain_indices.reverse();
    // If parentUuid chain was broken by a non-message node (e.g. system/snapshot) and covered
    // < 50% of messages, fall back to chronological non-sidechain order.
    if chain_indices.len() * 2 < records.len() && records.len() > 2 {
        return records;
    }
    chain_indices
        .into_iter()
        .map(|i| records[i].clone())
        .collect()
}

fn scan_claude_file(path: &Path) -> Option<CachedTranscriptScan> {
    let f = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut id = path.file_stem()?.to_str()?.to_owned();
    let mut title: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut model: Option<String> = None;
    let mut turns = 0usize;

    let mut line_buf = Vec::with_capacity(32 * 1024);
    let mut line_idx = 0usize;
    loop {
        line_buf.clear();
        match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let cur_idx = line_idx;
        line_idx += 1;

        if cur_idx >= 8
            && !bytes_contains(&line_buf, b"\"user\"")
            && !bytes_contains(&line_buf, b"\"assistant\"")
            && !bytes_contains(&line_buf, b"\"ai-title\"")
        {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line_buf) else {
            continue;
        };
        if let Some(sid) = v.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            id = sid.to_owned();
        }
        if cwd.is_none()
            && let Some(c) = v.get("cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            cwd = Some(c.to_owned());
        }
        if let Some(ts) = v.get("timestamp").and_then(Value::as_str) {
            last_ts = Some(ts.to_owned());
        }
        match v.get("type").and_then(Value::as_str) {
            Some("ai-title") => {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    title = Some(t.trim().to_owned());
                }
            }
            Some("user") => {
                if v.get("isSidechain").and_then(Value::as_bool) == Some(true)
                    || v.get("isMeta").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                let text =
                    extract_claude_user_text(v.get("message").and_then(|m| m.get("content")));
                let trimmed = text.trim();
                if !trimmed.is_empty() && !is_claude_internal_wrapper(trimmed) {
                    turns += 1;
                    if first_prompt.is_none() {
                        first_prompt = Some(trimmed.to_owned());
                    }
                }
            }
            Some("assistant") if v.get("isSidechain").and_then(Value::as_bool) != Some(true) => {
                if let Some(m) = v
                    .get("message")
                    .and_then(|msg| msg.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    model = Some(m.trim().to_owned());
                }
                turns += 1;
            }
            _ => {}
        }
    }

    if turns == 0 {
        return None;
    }

    Some(CachedTranscriptScan {
        id,
        title,
        first_prompt,
        cwd,
        last_ts,
        last_time_ms: None,
        model,
        turn_count: turns,
        exact_turns: true,
    })
}

fn extract_claude_user_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = b.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    parts.push(t.trim().to_owned());
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn extract_claude_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                b.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| b.as_str())
                    .map(ToOwned::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn summarize_claude_tool_input(input: Option<&Value>) -> String {
    let Some(v) = input else {
        return String::new();
    };
    for key in ["command", "cmd", "file_path", "path", "pattern", "query"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            return single_line_truncate(s, 140);
        }
    }
    single_line_truncate(&v.to_string(), 140)
}

fn is_claude_internal_wrapper(trimmed: &str) -> bool {
    trimmed.starts_with("<local-command-caveat>")
        || trimmed.starts_with("<command-name>")
        || trimmed.starts_with("<local-command-stdout>")
}

fn extract_claude_clean_user_prompt(v: &Value) -> Option<String> {
    let content = v.get("message").and_then(|m| m.get("content"))?;
    if let Some(s) = content.as_str() {
        return super::clean_prompt_title(s);
    }
    if let Some(arr) = content.as_array() {
        for block in arr {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = block.get("text").and_then(Value::as_str)
                && let Some(clean) = super::clean_prompt_title(t)
            {
                return Some(clean);
            }
        }
    }
    None
}

/// Single-pass parser for Claude Code `.jsonl` usage & session telemetry (deduplicating repeated
/// streaming rows per `message.id` by keeping the highest-token snapshot), shared by
/// `session::inspect_acp_session_telemetry` and `usage_stats`.
pub(crate) fn parse_claude_transcript_telemetry(
    path: &Path,
) -> Option<super::TranscriptUsageTelemetry> {
    let file = File::open(path).ok()?;
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("claude")
        .to_owned();
    let mut cwd: Option<String> = None;
    let mut custom_title: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut last_prompt: Option<String> = None;
    let mut last_model: Option<String> = None;
    let mut latest = {
        let m = file_mtime_epoch_and_rfc3339(path).0;
        if m > 0 {
            m
        } else {
            workbench_proto::now_unix_secs()
        }
    };
    let mut msg_id_to_idx: HashMap<String, usize> = HashMap::new();
    let mut turns: Vec<super::TranscriptTurnUsage> = Vec::new();

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let want = trimmed.contains("\"usage\"")
            || trimmed.contains("\"custom-title\"")
            || trimmed.contains("\"ai-title\"")
            || trimmed.contains("\"last-prompt\"")
            || (first_user.is_none()
                && (trimmed.contains("\"type\":\"user\"")
                    || trimmed.contains("\"type\": \"user\"")));
        if !want {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(sid) = v.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            session_id = sid.to_owned();
        }
        if cwd.is_none()
            && let Some(c) = v.get("cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            cwd = Some(c.to_owned());
        }
        match v.get("type").and_then(Value::as_str) {
            Some("custom-title") => {
                if let Some(t) = v.get("customTitle").and_then(Value::as_str)
                    && let Some(clean) = super::clean_prompt_title(t)
                {
                    custom_title = Some(clean);
                }
                continue;
            }
            Some("ai-title") => {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str)
                    && let Some(clean) = super::clean_prompt_title(t)
                {
                    ai_title = Some(clean);
                }
                continue;
            }
            Some("last-prompt") => {
                if let Some(t) = v.get("lastPrompt").and_then(Value::as_str)
                    && let Some(clean) = super::clean_prompt_title(t)
                {
                    last_prompt = Some(clean);
                }
                continue;
            }
            Some("user")
                if first_user.is_none()
                    && v.get("isMeta").and_then(Value::as_bool) != Some(true) =>
            {
                if let Some(clean) = extract_claude_clean_user_prompt(&v) {
                    first_user = Some(clean);
                }
            }
            _ => {}
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        if let Some(m) = msg.get("model").and_then(Value::as_str)
            && !m.trim().is_empty()
        {
            last_model = Some(m.trim().to_owned());
        }
        let Some(u) = msg
            .get("usage")
            .and_then(workbench_proto::parse_acp_usage_value)
        else {
            continue;
        };
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("claude")
            .to_owned();
        let unix_secs = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_epoch)
            .unwrap_or(latest);
        if unix_secs > latest {
            latest = unix_secs;
        }
        let turn = super::TranscriptTurnUsage {
            unix_secs,
            model,
            usage: u,
            has_visible_text: true,
        };
        if let Some(mid) = msg
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Some(&idx) = msg_id_to_idx.get(mid) {
                let prev = &turns[idx];
                let prev_tot = prev
                    .usage
                    .input_tokens
                    .saturating_add(prev.usage.output_tokens);
                let new_tot = turn
                    .usage
                    .input_tokens
                    .saturating_add(turn.usage.output_tokens);
                if new_tot >= prev_tot {
                    turns[idx] = turn;
                }
            } else {
                msg_id_to_idx.insert(mid.to_owned(), turns.len());
                turns.push(turn);
            }
        } else {
            turns.push(turn);
        }
    }

    let is_subagent = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("subagents"));
    let file_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("subagent");
    let effective_id = if is_subagent {
        format!("{session_id}:{file_stem}")
    } else {
        session_id.clone()
    };
    let effective_title = custom_title
        .or(ai_title)
        .or(first_user.clone())
        .or(last_prompt)
        .or_else(|| is_subagent.then(|| format!("Claude subagent ({file_stem})")));
    let last_ctx_tokens = turns.iter().rev().find_map(|t| {
        let step = t.usage.input_tokens.saturating_add(t.usage.output_tokens);
        (step > 0).then_some(step)
    });
    let turn_count = turns.len();

    Some(super::TranscriptUsageTelemetry {
        session_id: effective_id,
        title: effective_title,
        first_user,
        cwd,
        last_model,
        last_effort: None,
        last_ctx_tokens,
        ctx_window: None,
        last_ts: None,
        updated_unix: latest,
        turn_count,
        total_usage_override: None,
        turns,
    })
}
