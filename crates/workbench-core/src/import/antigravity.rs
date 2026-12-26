//! Import adapter for Antigravity CLI & Desktop App transcripts
//! (`~/.gemini/antigravity-cli/brain/<conversation-id>/.system_generated/logs/transcript.jsonl`
//! and `~/.gemini/antigravity/brain/<conversation-id>/.system_generated/logs/transcript.jsonl`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Subdirectories under `~/.gemini/` used by Antigravity CLI and Antigravity Desktop/App.
pub const AGY_APP_DATA_DIRS: &[&str] = &["antigravity-cli", "antigravity"];

/// Locate an Antigravity `transcript.jsonl` across both CLI (`antigravity-cli`) and Desktop App
/// (`antigravity`) data directories.
pub fn find_agy_transcript(home: &Path, conv_id: &str) -> Option<PathBuf> {
    let sid = conv_id.trim();
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return None;
    }
    for dir_name in AGY_APP_DATA_DIRS {
        let candidate = home
            .join(".gemini")
            .join(dir_name)
            .join("brain")
            .join(sid)
            .join(".system_generated/logs/transcript.jsonl");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

use anix_proto::provider::TokenUsage;
use serde_json::Value;

use crate::session::split_agy_model_and_effort;

use super::cache::{CachedTranscriptScan, bytes_contains, scan_transcripts_cached};
use super::{
    ExternalSessionSummary, ImportAdapter, ImportSource, ImportedConversation, ImportedRole,
    ImportedTurn, coalesce_turns, cwd_matches, file_mtime_epoch_and_rfc3339, format_imported_tool,
    normalize_title, parse_rfc3339_epoch, single_line_truncate,
};

#[derive(Debug, Default)]
pub struct AntigravityAdapter;

impl ImportAdapter for AntigravityAdapter {
    fn source(&self) -> ImportSource {
        ImportSource::Antigravity
    }

    fn can_parse(&self, path: &Path) -> bool {
        let Ok(f) = File::open(path) else {
            return false;
        };
        let reader = BufReader::new(f);
        for line in reader.lines().take(20).flatten() {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("step_index").is_some()
                && matches!(
                    v.get("type").and_then(Value::as_str),
                    Some("USER_INPUT" | "PLANNER_RESPONSE" | "GENERIC" | "CHECKPOINT")
                )
            {
                return true;
            }
        }
        false
    }

    fn discover(&self, home: &Path, current_cwd: &Path) -> Vec<ExternalSessionSummary> {
        struct AgyCandidate {
            conv_id: String,
            transcript: PathBuf,
            title_override: Option<String>,
            cwd_override: Option<String>,
        }

        let mut candidates: Vec<AgyCandidate> = Vec::new();
        for dir_name in AGY_APP_DATA_DIRS {
            let agy_root = home.join(".gemini").join(dir_name);
            let brain_dir = agy_root.join("brain");
            let Ok(entries) = fs::read_dir(&brain_dir) else {
                continue;
            };
            let annotations_dir = agy_root.join("annotations");
            let db_meta = load_agy_db_summaries(&agy_root.join("conversation_summaries.db"));
            for entry in entries.flatten() {
                let conv_dir = entry.path();
                if !conv_dir.is_dir() {
                    continue;
                }
                let transcript = conv_dir.join(".system_generated/logs/transcript.jsonl");
                if !transcript.is_file() {
                    continue;
                }
                let conv_id = entry.file_name().to_string_lossy().into_owned();
                let ann_title =
                    read_agy_annotation_title(&annotations_dir.join(format!("{conv_id}.pbtxt")));
                let db_row = db_meta.get(&conv_id);
                let title_override = ann_title.or_else(|| db_row.and_then(|r| r.title.clone()));
                let cwd_override = db_row.and_then(|r| r.cwd.clone());
                candidates.push(AgyCandidate {
                    conv_id,
                    transcript,
                    title_override,
                    cwd_override,
                });
            }
        }

        let paths: Vec<PathBuf> = candidates.iter().map(|c| c.transcript.clone()).collect();
        let scans = scan_transcripts_cached(
            home,
            ImportSource::Antigravity,
            &paths,
            |path, _| scan_agy_file(path),
            None::<fn(&Path) -> Option<CachedTranscriptScan>>,
        );

        let mut by_id: HashMap<String, ExternalSessionSummary> = HashMap::new();
        for (cand, scan_opt) in candidates.into_iter().zip(scans) {
            let Some(scan) = scan_opt else {
                continue;
            };
            let (mtime_epoch, mtime_rfc) = file_mtime_epoch_and_rfc3339(&cand.transcript);
            let (updated_epoch, updated_at) = match scan.last_ts {
                Some(ts) => {
                    let ep = parse_rfc3339_epoch(&ts).unwrap_or(mtime_epoch);
                    (ep, ts)
                }
                None => (mtime_epoch, mtime_rfc),
            };
            let short_id: String = cand.conv_id.chars().take(12).collect();
            let title = normalize_title(
                cand.title_override
                    .as_deref()
                    .or(scan.first_prompt.as_deref())
                    .unwrap_or(&short_id),
                &short_id,
            );
            let cwd = cand.cwd_override.or(scan.cwd);
            let matches = cwd_matches(cwd.as_deref(), current_cwd);
            let summary = ExternalSessionSummary {
                source: ImportSource::Antigravity,
                id: cand.conv_id.clone(),
                title,
                cwd,
                updated_at,
                updated_epoch,
                model: scan.model,
                turn_count: scan.turn_count,
                path: cand.transcript,
                matches_cwd: matches,
            };
            match by_id.get(&cand.conv_id) {
                Some(existing) if existing.updated_epoch >= summary.updated_epoch => {}
                _ => {
                    by_id.insert(cand.conv_id, summary);
                }
            }
        }
        by_id.into_values().collect()
    }

    fn load(&self, path: &Path) -> Result<ImportedConversation, String> {
        let f = File::open(path).map_err(|e| format!("open antigravity transcript failed: {e}"))?;
        let reader = BufReader::new(f);

        let conv_id = infer_agy_conv_id(path);
        let mut model: Option<String> = None;
        let mut original_cwd: Option<String> = None;
        let mut first_user_prompt: Option<String> = None;
        let mut raw_turns: Vec<ImportedTurn> = Vec::new();
        // Queue of `(tool_name, args_preview, ts)` awaiting subsequent `GENERIC` tool outputs.
        let mut pending_tools: VecDeque<(String, String, String)> = VecDeque::new();

        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let ts = v
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            match v.get("type").and_then(Value::as_str) {
                Some("USER_INPUT") => {
                    flush_unmatched_tools(&mut pending_tools, &mut raw_turns);
                    let raw = v.get("content").and_then(Value::as_str).unwrap_or("");
                    if original_cwd.is_none() {
                        original_cwd = extract_agy_cwd_hint(raw);
                    }
                    let clean = unwrap_agy_user_request(raw);
                    if clean.is_empty() {
                        continue;
                    }
                    if first_user_prompt.is_none() {
                        first_user_prompt = Some(clean.clone());
                    }
                    raw_turns.push(ImportedTurn {
                        role: ImportedRole::User,
                        ts,
                        text: clean,
                        reasoning: None,
                        usage: None,
                    });
                }
                Some("CHECKPOINT") => {
                    flush_unmatched_tools(&mut pending_tools, &mut raw_turns);
                    let summary = v
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !summary.is_empty() {
                        // Antigravity checkpoints supersede all prior uncompacted turns.
                        raw_turns.clear();
                        raw_turns.push(ImportedTurn {
                            role: ImportedRole::User,
                            ts,
                            text: format!("<checkpoint>\n{summary}\n</checkpoint>"),
                            reasoning: None,
                            usage: None,
                        });
                    }
                }
                Some("PLANNER_RESPONSE") => {
                    flush_unmatched_tools(&mut pending_tools, &mut raw_turns);
                    if let Some(m) = v.get("model").and_then(Value::as_str)
                        && !m.trim().is_empty()
                    {
                        let (base, _) = split_agy_model_and_effort(m);
                        model = Some(base);
                    }
                    let in_tok = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cache_tok = v
                        .get("cache_read_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let out_tok = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let turn_usage =
                        (in_tok > 0 || cache_tok > 0 || out_tok > 0).then_some(TokenUsage {
                            input_tokens: in_tok.saturating_add(cache_tok),
                            output_tokens: out_tok,
                            cached_tokens: (cache_tok > 0).then_some(cache_tok),
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                            cost: None,
                        });
                    let text = v
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_owned();
                    let reasoning = v
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);

                    if !text.is_empty() || reasoning.is_some() {
                        raw_turns.push(ImportedTurn {
                            role: ImportedRole::Assistant,
                            ts: ts.clone(),
                            text,
                            reasoning,
                            usage: turn_usage,
                        });
                    }
                    if let Some(calls) = v.get("tool_calls").and_then(Value::as_array) {
                        for tc in calls {
                            let name = tc.get("name").and_then(Value::as_str).unwrap_or("tool");
                            // Skip internal UI checklist updates to keep imported history clean.
                            if name == "update_steps" {
                                continue;
                            }
                            let args = summarize_agy_tool_args(tc.get("args"));
                            pending_tools.push_back((name.to_owned(), args, ts.clone()));
                        }
                    }
                }
                Some("GENERIC") => {
                    let out_raw = v.get("content").and_then(Value::as_str).unwrap_or("");
                    let is_err = v.get("error").is_some_and(|e| !e.is_null());
                    if let Some((name, args, call_ts)) = pending_tools.pop_front() {
                        raw_turns.push(ImportedTurn {
                            role: ImportedRole::Assistant,
                            ts: if ts.is_empty() { call_ts } else { ts },
                            text: format_imported_tool(&name, &args, Some(out_raw), is_err),
                            reasoning: None,
                            usage: None,
                        });
                    }
                }
                _ => {}
            }
        }
        flush_unmatched_tools(&mut pending_tools, &mut raw_turns);

        let turns = coalesce_turns(raw_turns);
        if turns.is_empty() {
            return Err("no user/assistant messages found in Antigravity transcript".into());
        }
        let annotation_title = infer_agy_root(path).and_then(|root| {
            read_agy_annotation_title(&root.join("annotations").join(format!("{conv_id}.pbtxt")))
        });
        let title = annotation_title
            .as_deref()
            .or(first_user_prompt.as_deref())
            .map(|t| normalize_title(t, &conv_id))
            .unwrap_or_else(|| conv_id.clone());

        Ok(ImportedConversation {
            source: ImportSource::Antigravity,
            original_id: conv_id,
            title,
            original_cwd,
            model,
            turns,
        })
    }
}

fn flush_unmatched_tools(
    pending: &mut VecDeque<(String, String, String)>,
    out: &mut Vec<ImportedTurn>,
) {
    while let Some((name, args, ts)) = pending.pop_front() {
        out.push(ImportedTurn {
            role: ImportedRole::Assistant,
            ts,
            text: format_imported_tool(&name, &args, None, false),
            reasoning: None,
            usage: None,
        });
    }
}

fn infer_agy_conv_id(path: &Path) -> String {
    // Expected: `.../<conv_id>/.system_generated/logs/transcript.jsonl`
    path.parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .or_else(|| path.file_stem().and_then(|s| s.to_str()))
        .unwrap_or("antigravity-session")
        .to_owned()
}

fn infer_agy_root(path: &Path) -> Option<&Path> {
    // Expected: `.../.gemini/antigravity-cli/brain/<conv_id>/.system_generated/logs/transcript.jsonl`
    let brain = path.parent()?.parent()?.parent()?.parent()?;
    if brain.file_name().and_then(|s| s.to_str()) == Some("brain") {
        brain.parent()
    } else {
        None
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct AgyDbMeta {
    pub(crate) title: Option<String>,
    pub(crate) cwd: Option<String>,
}

/// Bulk-load Antigravity conversation titles & workspace URIs from `conversation_summaries.db`
/// in a single fast read-only `sqlite3 -json` invocation (gracefully skipped if `sqlite3` is absent).
pub(crate) fn load_agy_db_summaries(db_path: &Path) -> HashMap<String, AgyDbMeta> {
    let mut out = HashMap::new();
    if !db_path.is_file() {
        return out;
    }
    let output = Command::new("sqlite3")
        .args(["-readonly", "-cmd", ".timeout 200", "-json"])
        .arg(db_path)
        .arg("SELECT conversation_id, title, workspace_uris FROM conversation_summaries;")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return out;
    };
    if !output.status.success() {
        return out;
    }
    let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&output.stdout) else {
        return out;
    };
    for row in rows {
        let Some(cid) = row.get("conversation_id").and_then(Value::as_str) else {
            continue;
        };
        if cid.is_empty() {
            continue;
        }
        let title = row
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let cwd = row
            .get("workspace_uris")
            .and_then(Value::as_str)
            .and_then(extract_first_workspace_cwd);
        out.insert(cid.to_owned(), AgyDbMeta { title, cwd });
    }
    out
}

fn extract_first_workspace_cwd(raw_json: &str) -> Option<String> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
        for item in arr {
            if let Some(uri) = item.as_str()
                && let Some(path) = decode_file_uri(uri)
            {
                return Some(path);
            }
        }
    }
    decode_file_uri(trimmed)
}

pub(super) fn decode_file_uri(uri: &str) -> Option<String> {
    workbench_proto::decode_file_uri(uri)
}

/// Read the `title:"..."` field from `~/.gemini/antigravity-cli/annotations/<conv_id>.pbtxt`.
fn read_agy_annotation_title(pbtxt_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(pbtxt_path).ok()?;
    parse_pbtxt_title(&raw)
}

pub(super) fn parse_pbtxt_title(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let rest = &raw[idx..];
        if let Some(after_key) = rest.strip_prefix("title:") {
            let prev_ok = idx == 0
                || bytes[idx - 1].is_ascii_whitespace()
                || matches!(bytes[idx - 1], b'{' | b',' | b';');
            if prev_ok {
                let s = after_key.trim_start();
                if let Some(val) = parse_pbtxt_quoted(s) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
        }
        // Advance to next char boundary.
        idx += rest.chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn parse_pbtxt_quoted(s: &str) -> Option<String> {
    let quote = *s.as_bytes().first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let b = &s.as_bytes()[1..];
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == quote {
            return String::from_utf8(out).ok();
        }
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            match b[i] {
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'\\' | b'"' | b'\'' => {
                    out.push(b[i]);
                    i += 1;
                }
                b'0'..=b'7' => {
                    let mut val = b[i] - b'0';
                    let mut consumed = 1;
                    while consumed < 3 && i + consumed < b.len() {
                        let next = b[i + consumed];
                        if (b'0'..=b'7').contains(&next) {
                            val = val.wrapping_mul(8).wrapping_add(next - b'0');
                            consumed += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(val);
                    i += consumed;
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    None
}

fn scan_agy_file(path: &Path) -> Option<CachedTranscriptScan> {
    let f = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut first_prompt: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut turns = 0usize;

    let mut line_buf = Vec::with_capacity(32 * 1024);
    loop {
        line_buf.clear();
        match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if !bytes_contains(&line_buf, b"\"USER_INPUT\"")
            && !bytes_contains(&line_buf, b"\"PLANNER_RESPONSE\"")
        {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line_buf) else {
            continue;
        };
        if let Some(ts) = v.get("created_at").and_then(Value::as_str) {
            last_ts = Some(ts.to_owned());
        }
        match v.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                let raw = v.get("content").and_then(Value::as_str).unwrap_or("");
                if cwd.is_none() {
                    cwd = extract_agy_cwd_hint(raw);
                }
                let clean = unwrap_agy_user_request(raw);
                if !clean.is_empty() {
                    turns += 1;
                    if first_prompt.is_none() {
                        first_prompt = Some(clean);
                    }
                }
            }
            Some("PLANNER_RESPONSE") => {
                if let Some(m) = v.get("model").and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    let (base, _) = split_agy_model_and_effort(m);
                    model = Some(base);
                }
                if v.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    turns += 1;
                }
            }
            _ => {}
        }
    }

    if turns == 0 {
        return None;
    }

    Some(CachedTranscriptScan {
        id: infer_agy_conv_id(path),
        title: None,
        first_prompt,
        cwd,
        last_ts,
        last_time_ms: None,
        model,
        turn_count: turns,
        exact_turns: true,
    })
}

pub(crate) fn unwrap_agy_user_request(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        let body = match after.find("</USER_REQUEST>") {
            Some(end) => &after[..end],
            None => after,
        };
        return body.trim().to_owned();
    }
    raw.trim().to_owned()
}

fn extract_agy_cwd_hint(raw: &str) -> Option<String> {
    for marker in ["cwd:", "Active Workspaces:\n- "] {
        if let Some(pos) = raw.find(marker) {
            let after = &raw[pos + marker.len()..];
            let line = after.lines().next()?.trim();
            if is_absolute_path_hint(line) {
                return Some(line.to_owned());
            }
        }
    }
    None
}

fn is_absolute_path_hint(line: &str) -> bool {
    if line.starts_with('/') {
        return true;
    }
    let b = line.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn summarize_agy_tool_args(args: Option<&Value>) -> String {
    let Some(v) = args else {
        return String::new();
    };
    for key in ["CommandLine", "Path", "query", "Target", "Pattern"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            return single_line_truncate(s, 140);
        }
    }
    single_line_truncate(&v.to_string(), 140)
}

/// Single-pass parser for Antigravity `transcript.jsonl` usage & session telemetry,
/// shared by `session::inspect_acp_session_telemetry` and `usage_stats`.
pub(crate) fn parse_agy_transcript_telemetry(
    path: &Path,
    conv_id: &str,
    brain_dir: Option<&Path>,
) -> Option<super::TranscriptUsageTelemetry> {
    let file = File::open(path).ok()?;
    let mut out = super::TranscriptUsageTelemetry {
        session_id: conv_id.to_owned(),
        updated_unix: {
            let m = file_mtime_epoch_and_rfc3339(path).0;
            if m > 0 {
                m
            } else {
                workbench_proto::now_unix_secs()
            }
        },
        ..Default::default()
    };

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_resp = trimmed.contains("\"PLANNER_RESPONSE\"");
        let is_user = out.first_user.is_none() && trimmed.contains("\"USER_INPUT\"");
        if !is_resp && !is_user {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") if out.first_user.is_none() => {
                if let Some(c) = v.get("content").and_then(Value::as_str)
                    && let Some(clean) = super::clean_prompt_title(c)
                {
                    out.first_user = Some(clean);
                }
            }
            Some("PLANNER_RESPONSE") => {
                out.turn_count = out.turn_count.saturating_add(1);
                let mut turn_model = "agy".to_owned();
                if let Some(raw_m) = v.get("model").and_then(Value::as_str)
                    && !raw_m.trim().is_empty()
                {
                    let (base, eff) = split_agy_model_and_effort(raw_m);
                    turn_model = base.clone();
                    out.last_model = Some(base);
                    out.last_effort = eff;
                }
                let in_tok = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cache_tok = v
                    .get("cache_read_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let out_tok = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                let step_ctx = in_tok.saturating_add(cache_tok).saturating_add(out_tok);
                if step_ctx > 0 {
                    out.last_ctx_tokens = Some(step_ctx);
                }
                let ts_str = v.get("created_at").and_then(Value::as_str);
                if let Some(ts) = ts_str {
                    out.last_ts = Some(ts.to_owned());
                }
                let unix_secs = ts_str
                    .and_then(parse_rfc3339_epoch)
                    .unwrap_or(out.updated_unix);
                if unix_secs > out.updated_unix {
                    out.updated_unix = unix_secs;
                }
                let has_visible_text = v
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| !c.trim().is_empty());
                if in_tok > 0 || cache_tok > 0 || out_tok > 0 || has_visible_text {
                    out.turns.push(super::TranscriptTurnUsage {
                        unix_secs,
                        model: turn_model,
                        usage: TokenUsage {
                            input_tokens: in_tok.saturating_add(cache_tok),
                            output_tokens: out_tok,
                            cached_tokens: (cache_tok > 0).then_some(cache_tok),
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                            cost: None,
                        },
                        has_visible_text,
                    });
                }
            }
            _ => {}
        }
    }

    if let Some(dir) = brain_dir {
        out.title = fs::read_to_string(dir.join("metadata.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                v.get("title")
                    .or_else(|| v.get("summary"))
                    .and_then(Value::as_str)
                    .map(|s| workbench_proto::truncate_single_line(s, 72))
            })
            .filter(|s| !s.is_empty());
    }

    Some(out)
}
