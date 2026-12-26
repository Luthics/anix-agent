//! Import adapter for DeepSeek Harness (`dsh`) Desktop & CLI session transcripts
//! (`~/.dsh/sessions/<workspace-slug>/<session-id>/session.v4.jsonl[.zstd|.zst]`,
//!  enriched with `~/.dsh/storages/session_projcache/sessions/<session-id>.json`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::cache::{
    CachedTranscriptScan, LARGE_ZST_BACKFILL_BYTES, bytes_contains, scan_transcripts_cached,
};
use super::{
    ExternalSessionSummary, ImportAdapter, ImportSource, ImportedConversation, ImportedRole,
    ImportedTurn, coalesce_turns, cwd_matches, epoch_to_rfc3339, file_mtime_epoch_and_rfc3339,
    format_imported_tool, normalize_title, open_maybe_zstd_reader, single_line_truncate,
    strip_windows_verbatim_prefix,
};

/// Upper bound on lines scanned during fast header-only fallback for giant (>4 MB) `.jsonl.zst[d]`
/// transcripts before background exact backfill computes full turns.
const MAX_FAST_HEADER_SCAN_LINES: usize = 260;

#[derive(Debug, Clone, Default)]
struct DshProjCacheEntry {
    cwd: Option<String>,
    title: Option<String>,
    first_prompt: Option<String>,
    turn_count: Option<usize>,
    created_at_ms: Option<i64>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    context_tokens: Option<u64>,
    context_window: Option<u32>,
}

/// Telemetry summary extracted from a local DeepSeek Harness (`~/.dsh`) session.
#[derive(Debug, Clone, Default)]
pub struct DshSessionTelemetry {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u32>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub turn_count: usize,
}

/// Resolve the DeepSeek Harness home directory (`$DSH_HOME` or `<home>/.dsh`).
pub fn resolve_dsh_home(home: &Path) -> PathBuf {
    std::env::var_os("DSH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".dsh"))
}

/// Locate a DeepSeek Harness session transcript file by session ID under `<dsh_home>/sessions/`.
pub fn find_dsh_session_file(home: &Path, session_id: &str) -> Option<PathBuf> {
    let sid = session_id.trim();
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return None;
    }
    let sessions_root = resolve_dsh_home(home).join("sessions");
    let rd = fs::read_dir(&sessions_root).ok()?;
    for ws_entry in rd.flatten() {
        let ws_path = ws_entry.path();
        if !ws_path.is_dir() {
            continue;
        }
        let sess_dir = ws_path.join(sid);
        if sess_dir.is_dir()
            && let Some(found) = pick_dsh_transcript_in_dir(&sess_dir)
        {
            return Some(found);
        }
    }
    None
}

/// Scan only the transcript header for model/effort/context-window metadata.
fn scan_dsh_transcript_header(
    home: &Path,
    sid: &str,
) -> (Option<String>, Option<String>, Option<u32>) {
    let mut model = None;
    let mut effort = None;
    let mut context_window = None;
    if let Some(transcript) = find_dsh_session_file(home, sid)
        && let Ok(reader) = open_maybe_zstd_reader(&transcript)
    {
        for line in reader.lines().map_while(Result::ok).take(120) {
            if line.len() > 256 * 1024 {
                continue;
            }
            if !line.contains("\"model/selection\"") && !line.contains("\"request/context\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(data) = v.get("data") else {
                continue;
            };
            match v.get("type").and_then(Value::as_str) {
                Some("model/selection") => {
                    if let Some(m) = data.get("model").and_then(Value::as_str)
                        && !m.trim().is_empty()
                    {
                        model = Some(m.trim().to_owned());
                    }
                    if let Some(eff) = data.get("reasoningEffort").and_then(Value::as_str)
                        && !eff.trim().is_empty()
                    {
                        effort = Some(eff.trim().to_owned());
                    }
                }
                Some("request/context") => {
                    if model.is_none()
                        && let Some(m) = data.get("model").and_then(Value::as_str)
                        && !m.trim().is_empty()
                    {
                        model = Some(m.trim().to_owned());
                    }
                    if context_window.is_none()
                        && let Some(w) = data.get("contextWindow").and_then(Value::as_u64)
                    {
                        context_window = u32::try_from(w.min(u32::MAX as u64)).ok();
                    }
                }
                _ => {}
            }
        }
    }
    (model, effort, context_window)
}

/// Inspect cached telemetry (`projcache` + transcript header) for a `dsh` session ID.
pub fn inspect_dsh_session_telemetry(home: &Path, session_id: &str) -> DshSessionTelemetry {
    let mut out = DshSessionTelemetry::default();
    let sid = session_id.trim();
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return out;
    }
    let dsh_home = resolve_dsh_home(home);
    if let Some(entry) = load_dsh_projcache_entry(&dsh_home, sid) {
        out.input_tokens = entry.input_tokens;
        out.cached_tokens = entry.cache_read_tokens;
        out.output_tokens = entry.output_tokens;
        out.context_tokens = entry.context_tokens;
        out.context_window = entry.context_window;
        if let Some(cnt) = entry.turn_count {
            out.turn_count = cnt;
        }
    }

    let (model, effort, hdr_win) = scan_dsh_transcript_header(home, sid);
    out.model = model;
    out.effort = effort;
    if out.context_window.is_none() {
        out.context_window = hdr_win;
    }
    out
}

/// Single-pass parser for a DSH `projcache/sessions/<id>.json` file for usage analytics
/// (never double-reads the projcache JSON).
pub(crate) fn parse_dsh_projcache_telemetry(
    path: &Path,
    home: &Path,
) -> Option<super::TranscriptUsageTelemetry> {
    let entry = parse_dsh_projcache_path(path)?;
    if entry.input_tokens == 0 && entry.output_tokens == 0 {
        return None;
    }
    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("dsh-session")
        .to_owned();
    let mtime = {
        let m = file_mtime_epoch_and_rfc3339(path).0;
        if m > 0 {
            m
        } else {
            workbench_proto::now_unix_secs()
        }
    };
    let created_secs = entry.created_at_ms.map(|ms| ms / 1000).unwrap_or(mtime);
    let updated_unix = mtime.max(created_secs);
    let (hdr_model, hdr_effort, hdr_win) = scan_dsh_transcript_header(home, &session_id);
    let model = hdr_model.unwrap_or_else(|| "deepseek".to_owned());
    let title = entry
        .title
        .or_else(|| entry.first_prompt.clone())
        .map(|s| workbench_proto::truncate_single_line(&s, 72))
        .filter(|s| !s.is_empty());

    Some(super::TranscriptUsageTelemetry {
        session_id,
        title,
        first_user: entry.first_prompt,
        cwd: entry.cwd,
        last_model: Some(model.clone()),
        last_effort: hdr_effort,
        last_ctx_tokens: entry.context_tokens,
        ctx_window: entry.context_window.or(hdr_win),
        last_ts: None,
        updated_unix,
        turn_count: entry.turn_count.unwrap_or(1),
        total_usage_override: None,
        turns: vec![super::TranscriptTurnUsage {
            unix_secs: updated_unix,
            model,
            usage: anix_proto::provider::TokenUsage {
                input_tokens: entry.input_tokens,
                output_tokens: entry.output_tokens,
                cached_tokens: (entry.cache_read_tokens > 0).then_some(entry.cache_read_tokens),
                cache_write_tokens: (entry.cache_write_tokens > 0)
                    .then_some(entry.cache_write_tokens),
                reasoning_tokens: None,
                cost: None,
            },
            has_visible_text: true,
        }],
    })
}

fn is_dsh_transcript_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name.starts_with("session.")
        && (name.ends_with(".jsonl.zstd")
            || name.ends_with(".jsonl.zst")
            || name.ends_with(".jsonl"))
}

fn pick_dsh_transcript_in_dir(dir: &Path) -> Option<PathBuf> {
    let preferred = [
        "session.v4.jsonl",
        "session.v4.jsonl.zstd",
        "session.v4.jsonl.zst",
        "session.jsonl",
        "session.jsonl.zstd",
        "session.jsonl.zst",
    ];
    for name in preferred {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    let rd = fs::read_dir(dir).ok()?;
    let mut matches: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_dsh_transcript_file(p))
        .collect();
    matches.sort();
    matches.pop()
}

fn find_dsh_root_for_transcript(path: &Path) -> Option<PathBuf> {
    for anc in path.ancestors() {
        if anc.join("storages").is_dir() && anc.join("sessions").is_dir() {
            return Some(anc.to_path_buf());
        }
    }
    None
}

fn parse_dsh_projcache_path(path: &Path) -> Option<DshProjCacheEntry> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let record = v.get("record")?;
    let identity = record.get("identity");
    let rows = record.get("rows");

    let cwd = identity
        .and_then(|i| i.get("cwd"))
        .and_then(Value::as_str)
        .map(strip_windows_verbatim_prefix)
        .and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
    let created_at_ms = identity
        .and_then(|i| i.get("createdAt"))
        .and_then(Value::as_i64);
    let title = rows
        .and_then(|r| r.get("title"))
        .and_then(|t| t.get("val"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let first_prompt = rows
        .and_then(|r| r.get("titleInput"))
        .and_then(|t| t.get("val"))
        .and_then(|val| val.get("first"))
        .and_then(|f| f.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let turn_count = rows
        .and_then(|r| r.get("titleInput"))
        .and_then(|t| t.get("val"))
        .and_then(|val| val.get("count"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let (input_tokens, cache_read_tokens, cache_write_tokens, output_tokens) = rows
        .and_then(|r| r.get("tokenUsage"))
        .and_then(|r| r.get("val"))
        .and_then(|val| val.get("totals"))
        .map(|totals| {
            let uncached = totals
                .get("uncachedInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cr = totals
                .get("cacheReadTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cw = totals
                .get("cacheWriteTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let out_tok = totals
                .get("outputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (
                uncached.saturating_add(cr).saturating_add(cw),
                cr,
                cw,
                out_tok,
            )
        })
        .unwrap_or((0, 0, 0, 0));
    let (context_tokens, context_window) = rows
        .and_then(|r| r.get("contextPressure"))
        .and_then(|r| r.get("val"))
        .map(|cp| {
            let toks = cp
                .get("pressureTokens")
                .or_else(|| cp.get("surfaceTokens"))
                .and_then(Value::as_u64);
            let win = cp
                .get("contextWindow")
                .and_then(Value::as_u64)
                .and_then(|w| u32::try_from(w.min(u32::MAX as u64)).ok());
            (toks, win)
        })
        .unwrap_or((None, None));

    Some(DshProjCacheEntry {
        cwd,
        title,
        first_prompt,
        turn_count,
        created_at_ms,
        input_tokens,
        cache_read_tokens,
        cache_write_tokens,
        output_tokens,
        context_tokens,
        context_window,
    })
}

fn load_dsh_projcache_entry(dsh_home: &Path, session_id: &str) -> Option<DshProjCacheEntry> {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
    {
        return None;
    }
    let path = dsh_home
        .join("storages")
        .join("session_projcache")
        .join("sessions")
        .join(format!("{session_id}.json"));
    parse_dsh_projcache_path(&path)
}

fn load_all_dsh_projcache(dsh_home: &Path) -> HashMap<String, DshProjCacheEntry> {
    let mut map = HashMap::new();
    let dir = dsh_home
        .join("storages")
        .join("session_projcache")
        .join("sessions");
    let Ok(rd) = fs::read_dir(dir) else {
        return map;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(parsed) = load_dsh_projcache_entry(dsh_home, stem) {
            map.insert(stem.to_owned(), parsed);
        }
    }
    map
}

#[derive(Debug, Default)]
pub struct DshAdapter;

impl ImportAdapter for DshAdapter {
    fn source(&self) -> ImportSource {
        ImportSource::Dsh
    }

    fn can_parse(&self, path: &Path) -> bool {
        let Ok(reader) = open_maybe_zstd_reader(path) else {
            return false;
        };
        for line in reader.lines().take(20).map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            match v.get("type").and_then(Value::as_str) {
                Some("session")
                    if v.get("version").and_then(Value::as_u64).is_some()
                        && (v.get("createdAt").is_some()
                            || v.get("agentPreset").is_some()
                            || v.get("delegationDepth").is_some()) =>
                {
                    return true;
                }
                Some(
                    "user/message" | "assistant/message" | "model/selection" | "request/context"
                    | "permission/preset",
                ) if v.get("data").is_some() => return true,
                _ => {}
            }
        }
        false
    }

    fn discover(&self, home: &Path, current_cwd: &Path) -> Vec<ExternalSessionSummary> {
        let dsh_home = resolve_dsh_home(home);
        let sessions_dir = dsh_home.join("sessions");
        if !sessions_dir.is_dir() {
            return Vec::new();
        }
        let cache = load_all_dsh_projcache(&dsh_home);
        let mut files = Vec::new();
        collect_dsh_transcripts(&sessions_dir, 0, &mut files);

        // Sort newest mtime first so dedup preserves the freshest copy of each session ID.
        files.sort_by(|a, b| {
            let a_mtime = fs::metadata(a).and_then(|m| m.modified()).ok();
            let b_mtime = fs::metadata(b).and_then(|m| m.modified()).ok();
            b_mtime.cmp(&a_mtime)
        });

        let scans = scan_transcripts_cached(
            home,
            ImportSource::Dsh,
            &files,
            |path, stamp| {
                let is_large_zst = matches!(
                    path.extension().and_then(|s| s.to_str()),
                    Some("zst" | "zstd")
                ) && stamp.size > LARGE_ZST_BACKFILL_BYTES;
                scan_dsh_file(path, is_large_zst)
            },
            Some(|path: &Path| scan_dsh_file(path, false)),
        );

        let mut seen_ids = HashSet::new();
        let mut out = Vec::new();
        for (path, scan_opt) in files.into_iter().zip(scans) {
            let Some(scan) = scan_opt else {
                continue;
            };
            if let Some(summary) = build_dsh_summary(&path, scan, current_cwd, &cache)
                && seen_ids.insert(summary.id.clone())
            {
                out.push(summary);
            }
        }
        out
    }

    fn load(&self, path: &Path) -> Result<ImportedConversation, String> {
        let reader =
            open_maybe_zstd_reader(path).map_err(|e| format!("open dsh session failed: {e}"))?;

        let mut session_id = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("dsh-session")
            .to_owned();
        let mut original_cwd: Option<String> = None;
        let mut model: Option<String> = None;
        let mut event_title: Option<String> = None;

        let mut records: Vec<Value> = Vec::new();
        let mut tool_results: HashMap<String, (String, bool)> = HashMap::new();

        for line_res in reader.lines() {
            let line = line_res.map_err(|e| format!("read dsh session failed: {e}"))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            match v.get("type").and_then(Value::as_str) {
                Some("session") => {
                    if let Some(sid) = v.get("id").and_then(Value::as_str)
                        && !sid.trim().is_empty()
                    {
                        session_id = sid.trim().to_owned();
                    }
                    if original_cwd.is_none()
                        && let Some(c) = v.get("cwd").and_then(Value::as_str)
                    {
                        let stripped = strip_windows_verbatim_prefix(c);
                        let clean = stripped.trim();
                        if !clean.is_empty() {
                            original_cwd = Some(clean.to_owned());
                        }
                    }
                }
                Some("model/selection") => {
                    if let Some(m) = v
                        .get("data")
                        .and_then(|d| d.get("model"))
                        .and_then(Value::as_str)
                        && !m.trim().is_empty()
                    {
                        model = Some(m.trim().to_owned());
                    }
                }
                Some("request/context") => {
                    if let Some(m) = v
                        .get("data")
                        .and_then(|d| d.get("model"))
                        .and_then(Value::as_str)
                        && !m.trim().is_empty()
                    {
                        model = Some(m.trim().to_owned());
                    }
                }
                Some("session/title") => {
                    if let Some(t) = v
                        .get("data")
                        .and_then(|d| d.get("title"))
                        .and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        event_title = Some(t.trim().to_owned());
                    }
                }
                Some("tool/result") => {
                    if let Some(msg) = v.get("data").and_then(|d| d.get("message"))
                        && let Some(cid) = msg
                            .get("toolCallId")
                            .or_else(|| msg.get("source").and_then(|s| s.get("callId")))
                            .and_then(Value::as_str)
                    {
                        let text = extract_dsh_text_blocks(msg.get("content"));
                        let is_err = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        tool_results.insert(cid.to_owned(), (text, is_err));
                    }
                }
                Some("user/message" | "assistant/message" | "tool/call") => {
                    records.push(v);
                }
                _ => {}
            }
        }

        let mut raw_turns: Vec<ImportedTurn> = Vec::new();
        let mut first_user_prompt: Option<String> = None;

        for v in &records {
            let ts = v
                .get("time")
                .and_then(Value::as_i64)
                .map(ms_to_rfc3339)
                .unwrap_or_default();
            let Some(data) = v.get("data") else {
                continue;
            };
            match v.get("type").and_then(Value::as_str) {
                Some("user/message") => {
                    if let Some(kind) = data
                        .get("source")
                        .and_then(|s| s.get("kind"))
                        .and_then(Value::as_str)
                        && kind != "user"
                    {
                        continue;
                    }
                    let text = extract_dsh_text_blocks(data.get("content"));
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if first_user_prompt.is_none() {
                        first_user_prompt = Some(trimmed.to_owned());
                    }
                    raw_turns.push(ImportedTurn {
                        role: ImportedRole::User,
                        ts,
                        text: trimmed.to_owned(),
                        reasoning: None,
                        usage: None,
                    });
                }
                Some("assistant/message") => {
                    let content = data
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .or_else(|| data.get("content"));
                    let (text, reasoning) = extract_dsh_assistant_blocks(content);
                    if text.is_empty() && reasoning.is_none() {
                        continue;
                    }
                    raw_turns.push(ImportedTurn {
                        role: ImportedRole::Assistant,
                        ts,
                        text,
                        reasoning,
                        usage: None,
                    });
                }
                Some("tool/call") => {
                    let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let args_raw = data
                        .get("arguments")
                        .map(|a| match a {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_default();
                    let args_preview = summarize_dsh_args(&args_raw);
                    let (out, is_err) = data
                        .get("callId")
                        .and_then(Value::as_str)
                        .and_then(|cid| tool_results.get(cid))
                        .map(|(t, e)| (Some(t.as_str()), *e))
                        .unwrap_or((None, false));
                    raw_turns.push(ImportedTurn {
                        role: ImportedRole::Assistant,
                        ts,
                        text: format_imported_tool(name, &args_preview, out, is_err),
                        reasoning: None,
                        usage: None,
                    });
                }
                _ => {}
            }
        }

        let turns = coalesce_turns(raw_turns);
        if turns.is_empty() {
            return Err("no user/assistant messages found in DeepSeek Harness session".into());
        }

        let cached = find_dsh_root_for_transcript(path)
            .and_then(|root| load_dsh_projcache_entry(&root, &session_id));
        if original_cwd.is_none()
            && let Some(ref c) = cached
        {
            original_cwd = c.cwd.clone();
        }
        let title = cached
            .and_then(|c| c.title)
            .or(event_title)
            .or_else(|| {
                first_user_prompt
                    .as_deref()
                    .map(|t| normalize_title(t, &session_id))
            })
            .unwrap_or_else(|| session_id.clone());

        Ok(ImportedConversation {
            source: ImportSource::Dsh,
            original_id: session_id,
            title,
            original_cwd,
            model,
            turns,
        })
    }
}

fn collect_dsh_transcripts(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 || !dir.is_dir() {
        return;
    }
    if depth == 2 {
        if let Some(found) = pick_dsh_transcript_in_dir(dir) {
            out.push(found);
        }
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_dsh_transcripts(&p, depth + 1, out);
        } else if p.is_file() && is_dsh_transcript_file(&p) {
            out.push(p);
        }
    }
}

fn scan_dsh_file(path: &Path, fast_header_only: bool) -> Option<CachedTranscriptScan> {
    let mut reader = open_maybe_zstd_reader(path).ok()?;
    let mut id = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("dsh-session")
        .to_owned();
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut event_title: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut last_time_ms: Option<i64> = None;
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
                || (cur_idx >= 60
                    && turns > 0
                    && cwd.is_some()
                    && model.is_some()
                    && (event_title.is_some() || first_prompt.is_some())))
        {
            truncated = true;
            break;
        }
        if !bytes_contains(&line_buf, b"\"session\"")
            && !bytes_contains(&line_buf, b"\"model/selection\"")
            && !bytes_contains(&line_buf, b"\"request/context\"")
            && !bytes_contains(&line_buf, b"\"session/title\"")
            && !bytes_contains(&line_buf, b"\"user/message\"")
            && !bytes_contains(&line_buf, b"\"assistant/message\"")
        {
            continue;
        }
        if line_buf.len() > 2 * 1024 * 1024 {
            if bytes_contains(&line_buf, b"\"user/message\"")
                || bytes_contains(&line_buf, b"\"assistant/message\"")
            {
                turns += 1;
            }
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line_buf) else {
            continue;
        };
        if let Some(t_ms) = v.get("time").and_then(Value::as_i64) {
            last_time_ms = Some(last_time_ms.map_or(t_ms, |prev| prev.max(t_ms)));
        }
        match v.get("type").and_then(Value::as_str) {
            Some("session") => {
                if let Some(sid) = v.get("id").and_then(Value::as_str)
                    && !sid.trim().is_empty()
                {
                    id = sid.trim().to_owned();
                }
                if cwd.is_none()
                    && let Some(c) = v.get("cwd").and_then(Value::as_str)
                {
                    let stripped = strip_windows_verbatim_prefix(c);
                    let clean = stripped.trim();
                    if !clean.is_empty() {
                        cwd = Some(clean.to_owned());
                    }
                }
                if let Some(t_ms) = v.get("createdAt").and_then(Value::as_i64) {
                    last_time_ms = Some(last_time_ms.map_or(t_ms, |prev| prev.max(t_ms)));
                }
            }
            Some("model/selection" | "request/context") => {
                if let Some(m) = v
                    .get("data")
                    .and_then(|d| d.get("model"))
                    .and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    model = Some(m.trim().to_owned());
                }
            }
            Some("session/title") => {
                if let Some(t) = v
                    .get("data")
                    .and_then(|d| d.get("title"))
                    .and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    event_title = Some(t.trim().to_owned());
                }
            }
            Some("user/message") => {
                if let Some(data) = v.get("data") {
                    let is_human = data
                        .get("source")
                        .and_then(|s| s.get("kind"))
                        .and_then(Value::as_str)
                        .is_none_or(|k| k == "user");
                    if is_human {
                        let text = extract_dsh_text_blocks(data.get("content"));
                        let clean = text.trim();
                        if !clean.is_empty() {
                            turns += 1;
                            if first_prompt.is_none() {
                                first_prompt = Some(clean.to_owned());
                            }
                        }
                    }
                }
            }
            Some("assistant/message") => {
                if let Some(data) = v.get("data") {
                    let content = data
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .or_else(|| data.get("content"));
                    let (text, reasoning) = extract_dsh_assistant_blocks(content);
                    if !text.is_empty() || reasoning.is_some() {
                        turns += 1;
                    }
                }
            }
            _ => {}
        }
    }

    Some(CachedTranscriptScan {
        id,
        title: event_title,
        first_prompt,
        cwd,
        last_ts: None,
        last_time_ms,
        model,
        turn_count: if truncated { 0 } else { turns },
        exact_turns: !truncated,
    })
}

fn build_dsh_summary(
    path: &Path,
    scan: CachedTranscriptScan,
    current_cwd: &Path,
    cache: &HashMap<String, DshProjCacheEntry>,
) -> Option<ExternalSessionSummary> {
    let cached_entry = cache.get(&scan.id);
    let cwd = scan
        .cwd
        .or_else(|| cached_entry.and_then(|e| e.cwd.clone()));
    let first_prompt = scan
        .first_prompt
        .or_else(|| cached_entry.and_then(|e| e.first_prompt.clone()));
    let effective_turns = cached_entry
        .and_then(|e| e.turn_count)
        .map(|c| c.max(scan.turn_count))
        .unwrap_or(scan.turn_count);
    // Keep fast-scanned giant `.zst` entries alive (they had `turns > 0` or `projcache` metadata),
    // while filtering genuinely empty 0-turn transcripts.
    if effective_turns == 0 && scan.exact_turns {
        return None;
    }

    let (mtime_epoch, mtime_rfc) = file_mtime_epoch_and_rfc3339(path);
    let event_epoch = scan
        .last_time_ms
        .or_else(|| cached_entry.and_then(|e| e.created_at_ms))
        .map(|ms| ms / 1000);
    let (updated_epoch, updated_at) = match event_epoch {
        Some(ep) if ep > mtime_epoch => (ep, epoch_to_rfc3339(ep)),
        _ if mtime_epoch > 0 => (mtime_epoch, mtime_rfc),
        Some(ep) => (ep, epoch_to_rfc3339(ep)),
        None => (0, String::new()),
    };

    let title = cached_entry
        .and_then(|e| e.title.clone())
        .or(scan.title)
        .unwrap_or_else(|| normalize_title(first_prompt.as_deref().unwrap_or(&scan.id), &scan.id));
    let matches = cwd_matches(cwd.as_deref(), current_cwd);

    Some(ExternalSessionSummary {
        source: ImportSource::Dsh,
        id: scan.id,
        title,
        cwd,
        updated_at,
        updated_epoch,
        model: scan.model,
        turn_count: effective_turns,
        path: path.to_path_buf(),
        matches_cwd: matches,
    })
}

fn ms_to_rfc3339(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    epoch_to_rfc3339(ms / 1000)
}

fn extract_dsh_text_blocks(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                let kind = b.get("type").and_then(Value::as_str);
                if matches!(kind, Some("text") | None) {
                    b.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_dsh_assistant_blocks(content: Option<&Value>) -> (String, Option<String>) {
    match content {
        Some(Value::String(s)) => (s.trim().to_owned(), None),
        Some(Value::Array(blocks)) => {
            let mut texts = Vec::new();
            let mut reasonings = Vec::new();
            for b in blocks {
                let Some(text) = b.get("text").and_then(Value::as_str) else {
                    continue;
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match b.get("type").and_then(Value::as_str) {
                    Some("reasoning" | "thinking") => reasonings.push(trimmed),
                    Some("text") | None => texts.push(trimmed),
                    _ => {}
                }
            }
            let reasoning = (!reasonings.is_empty()).then(|| reasonings.join("\n\n"));
            (texts.join("\n\n"), reasoning)
        }
        _ => (String::new(), None),
    }
}

fn summarize_dsh_args(raw: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        for key in [
            "command",
            "cmd",
            "file_path",
            "path",
            "pattern",
            "query",
            "url",
            "description",
        ] {
            if let Some(s) = v.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return single_line_truncate(s, 140);
            }
        }
    }
    single_line_truncate(raw, 140)
}
