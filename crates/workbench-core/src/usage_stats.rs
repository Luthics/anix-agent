//! Multi-source token usage & cost aggregator for local and cluster-wide analytics.
//!
//! Aggregates per-turn and per-session token consumption across:
//! 1. Native Anix sessions (`<sessions_root>/*/*/wal/*.wal.jsonl`)
//! 2. Anix-managed ACP sessions (`<sessions_root>/*/*/acp-bridge.jsonl`)
//! 3. External local coding-agent transcripts (optional `include_external`, deduplicated against
//!    Anix-managed sessions via `(backend, external_id)`):
//!    - Antigravity (`~/.gemini/antigravity[-cli]/brain/*/transcript.jsonl`)
//!    - Codex (`~/.codex/{sessions,archived_sessions}/**/*.jsonl[.zst]`)
//!    - Claude Code (`~/.claude/projects/*/*.jsonl`)
//!    - DeepSeek Harness (`~/.dsh/storages/session_projcache/sessions/*.json`)
//!
//! Uses a global `(path, size, mtime_ns)` in-memory cache so repeated dashboard refreshes and
//! multi-node Hive fan-out queries complete in milliseconds without re-decompressing `.jsonl.zst`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anix_proto::provider::TokenUsage;
use anix_proto::wal::WalEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::import::{
    AGY_APP_DATA_DIRS, AgyDbMeta, load_agy_db_summaries, open_maybe_zstd_reader,
    resolve_codex_home, resolve_dsh_home, unwrap_agy_user_request,
};
use crate::models::{ModelsCacheFile, ModelsFile};
use crate::pricing::{convert_currency, now_unix_secs, parse_rfc3339_unix};
use crate::session::{SessionMeta, now_rfc3339, parse_acp_usage_value, split_agy_model_and_effort};

/// Normalized token & cost accumulator bucket.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageBucket {
    /// Total input tokens (inclusive of `cached_tokens` + `cache_write_tokens`).
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
    pub sessions: u64,
}

impl UsageBucket {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn add_turn(&mut self, u: &TokenUsage, cost_usd: f64) {
        self.input_tokens = self.input_tokens.saturating_add(u.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(u.output_tokens);
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(u.cached_tokens.unwrap_or(0));
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(u.cache_write_tokens.unwrap_or(0));
        self.reasoning_tokens = self
            .reasoning_tokens
            .saturating_add(u.reasoning_tokens.unwrap_or(0));
        if cost_usd.is_finite() && cost_usd > 0.0 {
            self.cost_usd += cost_usd;
        }
        self.turns = self.turns.saturating_add(1);
    }

    pub fn merge_from(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        if other.cost_usd.is_finite() && other.cost_usd > 0.0 {
            self.cost_usd += other.cost_usd;
        }
        self.turns = self.turns.saturating_add(other.turns);
        self.sessions = self.sessions.saturating_add(other.sessions);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyUsagePoint {
    /// UTC calendar day (`YYYY-MM-DD`).
    pub date: String,
    pub totals: UsageBucket,
    pub by_backend: BTreeMap<String, u64>,
    pub by_model: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamedUsageBucket {
    pub name: String,
    pub usage: UsageBucket,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUsageBucket {
    pub model: String,
    pub backend: String,
    pub usage: UsageBucket,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionUsageRank {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anix_session_id: Option<String>,
    pub title: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub updated_at: String,
    pub usage: UsageBucket,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarDayPoint {
    /// UTC calendar day (`YYYY-MM-DD`).
    pub date: String,
    pub tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeUsageStats {
    pub node_id: String,
    pub generated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_days: Option<u32>,
    pub include_external: bool,
    pub usd_to_cny: f64,
    pub totals: UsageBucket,
    pub daily: Vec<DailyUsagePoint>,
    /// Compact 53-week (371-day) daily rollup for the annual activity calendar, always populated
    /// regardless of `range_days` so the UI never needs a second RPC per node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calendar_daily: Vec<CalendarDayPoint>,
    pub by_backend: Vec<NamedUsageBucket>,
    pub by_model: Vec<ModelUsageBucket>,
    pub top_sessions: Vec<SessionUsageRank>,
    pub active_days: u32,
    pub current_streak: u32,
    pub longest_streak: u32,
    pub scanned_files: usize,
    pub cache_hits: usize,
}

#[derive(Debug, Clone)]
struct ParsedTurn {
    unix_secs: i64,
    model: String,
    usage: TokenUsage,
}

#[derive(Debug, Clone)]
struct ParsedSessionFile {
    session_id: String,
    title: String,
    backend: String,
    cwd: Option<String>,
    updated_unix: i64,
    turns: Vec<ParsedTurn>,
}

#[derive(Debug, Clone)]
struct CachedFileEntry {
    size: u64,
    mtime_ns: u128,
    parsed: Option<ParsedSessionFile>,
}

static FILE_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedFileEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
struct CachedClaudeJsonEntry {
    claude_sig: (u64, u128),
    history_sig: Option<(u64, u128)>,
    sessions: Vec<ParsedSessionFile>,
}

static CLAUDE_JSON_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedClaudeJsonEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
struct CachedAgyDbEntry {
    sig: (u64, u128),
    summaries: HashMap<String, AgyDbMeta>,
}

static AGY_DB_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedAgyDbEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
struct AnixAcpLink {
    anix_session_id: String,
    title: Option<String>,
    updated_at: String,
}

fn load_agy_db_summaries_cached(db_path: &Path) -> HashMap<String, AgyDbMeta> {
    let Some(sig) = file_sig(db_path) else {
        return HashMap::new();
    };
    if let Ok(guard) = AGY_DB_CACHE.lock()
        && let Some(entry) = guard.get(db_path)
        && entry.sig == sig
    {
        return entry.summaries.clone();
    }
    let summaries = load_agy_db_summaries(db_path);
    if let Ok(mut guard) = AGY_DB_CACHE.lock() {
        guard.insert(
            db_path.to_path_buf(),
            CachedAgyDbEntry {
                sig,
                summaries: summaries.clone(),
            },
        );
    }
    summaries
}

fn insert_anix_acp_link(
    map: &mut HashMap<(String, String), AnixAcpLink>,
    backend: String,
    ext_id: String,
    meta: &SessionMeta,
) {
    let candidate = AnixAcpLink {
        anix_session_id: meta.id.clone(),
        title: clean_anix_session_title(&meta.title),
        updated_at: meta.updated_at.clone(),
    };
    let key = (backend, ext_id);
    let replace = match map.get(&key) {
        None => true,
        Some(prev) => {
            (candidate.title.is_some(), candidate.updated_at.as_str())
                > (prev.title.is_some(), prev.updated_at.as_str())
        }
    };
    if replace {
        map.insert(key, candidate);
    }
}

fn apply_anix_acp_link(
    map: &HashMap<(String, String), AnixAcpLink>,
    key: &(String, String),
    parsed: &mut ParsedSessionFile,
) -> Option<String> {
    let link = map.get(key)?;
    if let Some(ref title) = link.title {
        parsed.title = title.clone();
    }
    Some(link.anix_session_id.clone())
}

fn file_sig(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((meta.len(), mtime_ns))
}

fn load_cached<F>(
    path: &Path,
    scanned_files: &mut usize,
    cache_hits: &mut usize,
    parser: F,
) -> Option<ParsedSessionFile>
where
    F: FnOnce(&Path) -> Option<ParsedSessionFile>,
{
    let (size, mtime_ns) = file_sig(path)?;
    *scanned_files += 1;
    if let Ok(guard) = FILE_CACHE.lock()
        && let Some(entry) = guard.get(path)
        && entry.size == size
        && entry.mtime_ns == mtime_ns
    {
        *cache_hits += 1;
        return entry.parsed.clone();
    }
    let parsed = parser(path);
    if let Ok(mut guard) = FILE_CACHE.lock() {
        // Bound cache cardinality on long-lived daemons.
        if guard.len() > 8_000 {
            guard.clear();
        }
        guard.insert(
            path.to_path_buf(),
            CachedFileEntry {
                size,
                mtime_ns,
                parsed: parsed.clone(),
            },
        );
    }
    parsed
}

/// Collect token & cost statistics on this host across native Anix WALs, ACP bridge logs, and
/// (when `include_external == true`) external local agent transcripts with automatic dedup.
pub fn collect_node_usage_stats(
    node_id: &str,
    home_dir: &Path,
    sessions_root: &Path,
    range_days: Option<u32>,
    include_external: bool,
) -> NodeUsageStats {
    let now_secs = now_unix_secs();
    let cutoff_secs = range_days.map(|d| now_secs.saturating_sub(i64::from(d) * 86_400));

    let (_, models_file, _) = ModelsFile::load_default();
    let models_cache = ModelsCacheFile::load_default();
    let empty_fx = BTreeMap::new();
    let usd_to_cny = convert_currency(1.0, "USD", "CNY", &models_file.fx_rates, &empty_fx)
        .map(|(v, _)| v)
        .unwrap_or(7.25);

    let mut scanned_files = 0usize;
    let mut cache_hits = 0usize;

    // 1. Collect all Anix-managed sessions under `sessions_root`.
    // Map `(backend, acp_session_id) -> AnixAcpLink` strictly for ACP-managed sessions (never
    // imported snapshots) so external transcripts link back to their Anix ACP session, inherit its
    // Anix title, and never double-count against `acp-bridge.jsonl`.
    let mut anix_acp_links: HashMap<(String, String), AnixAcpLink> = HashMap::new();
    let mut anix_sessions: Vec<(SessionMeta, Option<ParsedSessionFile>)> = Vec::new();

    if let Ok(proj_rd) = fs::read_dir(sessions_root) {
        for proj_entry in proj_rd.flatten() {
            let proj_dir = proj_entry.path();
            if !proj_dir.is_dir() {
                continue;
            }
            let Ok(sess_rd) = fs::read_dir(&proj_dir) else {
                continue;
            };
            for sess_entry in sess_rd.flatten() {
                let sdir = sess_entry.path();
                if !sdir.is_dir() {
                    continue;
                }
                let meta_path = sdir.join("meta.json");
                let Ok(raw_meta) = fs::read_to_string(&meta_path) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw_meta) else {
                    continue;
                };
                if let Some(ref prof) = meta.acp_profile {
                    let backend = normalize_backend_name(prof);
                    if let Some(ref ext_id) = meta.acp_session_id
                        && !ext_id.trim().is_empty()
                    {
                        insert_anix_acp_link(
                            &mut anix_acp_links,
                            backend.clone(),
                            ext_id.trim().to_owned(),
                            &meta,
                        );
                    }
                    let bp = sdir.join("acp-bridge.jsonl");
                    let mut parsed = if bp.is_file() {
                        let m_clone = meta.clone();
                        let b_clone = backend.clone();
                        load_cached(&bp, &mut scanned_files, &mut cache_hits, |p| {
                            parse_acp_bridge_file(p, &m_clone, &b_clone)
                        })
                    } else if backend == "dsh"
                        && let Some(ref ext_id) = meta.acp_session_id
                    {
                        let dsh_cache = resolve_dsh_home(home_dir)
                            .join("storages")
                            .join("session_projcache")
                            .join("sessions")
                            .join(format!("{ext_id}.json"));
                        if dsh_cache.is_file() {
                            load_cached(&dsh_cache, &mut scanned_files, &mut cache_hits, |p| {
                                parse_dsh_projcache_file(p, home_dir)
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    // Refresh title from live `meta.json` even on `FILE_CACHE` hit so renames
                    // apply immediately and `[acp:...]` prefixes stay clean.
                    if let Some(ref mut p) = parsed
                        && let Some(clean) = clean_anix_session_title(&meta.title)
                    {
                        p.title = clean;
                    }
                    anix_sessions.push((meta, parsed));
                } else {
                    // Native Anix WAL session
                    let wal_path = if meta.active_wal.is_file() {
                        meta.active_wal.clone()
                    } else {
                        sdir.join("wal").join("session.wal.jsonl")
                    };
                    let mut parsed = if wal_path.is_file() {
                        let m_clone = meta.clone();
                        load_cached(&wal_path, &mut scanned_files, &mut cache_hits, |p| {
                            parse_native_wal_file(p, &m_clone)
                        })
                    } else {
                        None
                    };
                    if let Some(ref mut p) = parsed
                        && let Some(clean) = clean_anix_session_title(&meta.title)
                    {
                        p.title = clean;
                    }
                    anix_sessions.push((meta, parsed));
                }
            }
        }
    }

    // 2. Collect external local agent transcripts when `include_external == true`.
    let mut external_sessions: Vec<(ParsedSessionFile, Option<String>)> = Vec::new();
    let mut covered_external_keys: HashSet<(String, String)> = HashSet::new();

    if include_external {
        // 2a. Antigravity (`~/.gemini/antigravity[-cli]/brain/*/transcript.jsonl`)
        let mut seen_agy: HashSet<String> = HashSet::new();
        for dir_name in AGY_APP_DATA_DIRS {
            let agy_root = home_dir.join(".gemini").join(dir_name);
            let brain = agy_root.join("brain");
            let Ok(rd) = fs::read_dir(&brain) else {
                continue;
            };
            let db_summaries =
                load_agy_db_summaries_cached(&agy_root.join("conversation_summaries.db"));
            for entry in rd.flatten() {
                let d = entry.path();
                if !d.is_dir() {
                    continue;
                }
                let Some(conv_id) = d.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !seen_agy.insert(conv_id.to_owned()) {
                    continue;
                }
                let tp = d.join(".system_generated/logs/transcript.jsonl");
                if !tp.is_file() {
                    continue;
                }
                if let Some(mut parsed) =
                    load_cached(&tp, &mut scanned_files, &mut cache_hits, |p| {
                        parse_agy_transcript_file(p, conv_id, &d)
                    })
                {
                    if let Some(db_meta) = db_summaries.get(&parsed.session_id) {
                        if let Some(ref db_title) = db_meta.title
                            && !db_title.trim().is_empty()
                        {
                            parsed.title = truncate_title(db_title);
                        }
                        if parsed.cwd.is_none() && db_meta.cwd.is_some() {
                            parsed.cwd = db_meta.cwd.clone();
                        }
                    }
                    let key = ("agy".to_owned(), parsed.session_id.clone());
                    let linked = apply_anix_acp_link(&anix_acp_links, &key, &mut parsed);
                    covered_external_keys.insert(key);
                    external_sessions.push((parsed, linked));
                }
            }
        }

        // 2b. Codex (`~/.codex/{sessions,archived_sessions}/**/*.jsonl[.zst]`)
        let codex_home = resolve_codex_home(home_dir);
        let codex_titles = load_codex_titles(&codex_home);
        let mut codex_files = Vec::new();
        collect_files_recursive(&codex_home.join("sessions"), 0, 5, &mut codex_files, |p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".jsonl") || n.ends_with(".jsonl.zst"))
        });
        collect_files_recursive(
            &codex_home.join("archived_sessions"),
            0,
            5,
            &mut codex_files,
            |p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".jsonl") || n.ends_with(".jsonl.zst"))
            },
        );
        // Prefer uncompressed `.jsonl` over `.jsonl.zst`, newest first.
        codex_files.sort_by(|a, b| {
            let az = a.extension().and_then(|s| s.to_str()) == Some("zst");
            let bz = b.extension().and_then(|s| s.to_str()) == Some("zst");
            let am = fs::metadata(a).and_then(|m| m.modified()).ok();
            let bm = fs::metadata(b).and_then(|m| m.modified()).ok();
            az.cmp(&bz).then_with(|| bm.cmp(&am))
        });
        let mut seen_codex: HashSet<String> = HashSet::new();
        for fp in codex_files {
            if let Some(mut parsed) = load_cached(&fp, &mut scanned_files, &mut cache_hits, |p| {
                parse_codex_rollout_file(p)
            }) {
                if !seen_codex.insert(parsed.session_id.clone()) {
                    continue;
                }
                if let Some(t) = codex_titles.get(&parsed.session_id)
                    && !t.is_empty()
                {
                    parsed.title = t.clone();
                }
                let key = ("codex".to_owned(), parsed.session_id.clone());
                let linked = apply_anix_acp_link(&anix_acp_links, &key, &mut parsed);
                covered_external_keys.insert(key);
                external_sessions.push((parsed, linked));
            }
        }

        // 2c. Claude Code (`~/.claude/projects/*/*.jsonl` + `subagents/agent-*.jsonl` + `stats-cache.json`)
        let claude_root = home_dir.join(".claude/projects");
        let mut claude_files = Vec::new();
        collect_files_recursive(&claude_root, 0, 4, &mut claude_files, |p| {
            p.extension().and_then(|s| s.to_str()) == Some("jsonl")
        });
        let mut seen_claude: HashSet<String> = HashSet::new();
        let mut covered_claude_dates: HashSet<String> = HashSet::new();
        for fp in claude_files {
            if let Some(mut parsed) = load_cached(&fp, &mut scanned_files, &mut cache_hits, |p| {
                parse_claude_transcript_file(p)
            }) {
                if !seen_claude.insert(parsed.session_id.clone()) {
                    continue;
                }
                for turn in &parsed.turns {
                    let ts = if turn.unix_secs > 0 {
                        turn.unix_secs
                    } else {
                        parsed.updated_unix
                    };
                    if ts > 0 {
                        covered_claude_dates.insert(unix_secs_to_date(ts));
                    }
                }
                let key = ("claude".to_owned(), parsed.session_id.clone());
                let linked = apply_anix_acp_link(&anix_acp_links, &key, &mut parsed);
                covered_external_keys.insert(key);
                external_sessions.push((parsed, linked));
            }
        }
        // Recover older Claude Code usage pruned by `.last-cleanup` from `~/.claude/stats-cache.json`
        // for calendar dates not already covered by surviving `.jsonl` files (zero double-counting).
        let mut stats_cache_dates: HashSet<String> = HashSet::new();
        let claude_stats_cache = home_dir.join(".claude/stats-cache.json");
        if claude_stats_cache.is_file()
            && let Some(mut archived) = load_cached(
                &claude_stats_cache,
                &mut scanned_files,
                &mut cache_hits,
                parse_claude_stats_cache_file,
            )
        {
            archived.turns.retain(|t| {
                t.unix_secs <= 0 || !covered_claude_dates.contains(&unix_secs_to_date(t.unix_secs))
            });
            for t in &archived.turns {
                if t.unix_secs > 0 {
                    stats_cache_dates.insert(unix_secs_to_date(t.unix_secs));
                }
            }
            if !archived.turns.is_empty() {
                external_sessions.push((archived, None));
            }
        }
        // Recover per-project last-session token breakdowns from `~/.claude.json` for sessions
        // whose `.jsonl` was deleted by Claude Code's 30-day cleanup (cross-referenced with
        // `~/.claude/history.jsonl` for exact timestamps/titles; deduplicated against both
        // surviving `.jsonl` files and `stats-cache.json` dates).
        let recovered_claude_json =
            load_claude_json_cached(home_dir, &mut scanned_files, &mut cache_hits);
        for mut sess in recovered_claude_json {
            if seen_claude.contains(&sess.session_id) {
                continue;
            }
            if sess.updated_unix > 0
                && stats_cache_dates.contains(&unix_secs_to_date(sess.updated_unix))
            {
                continue;
            }
            seen_claude.insert(sess.session_id.clone());
            let key = ("claude".to_owned(), sess.session_id.clone());
            let linked = apply_anix_acp_link(&anix_acp_links, &key, &mut sess);
            covered_external_keys.insert(key);
            external_sessions.push((sess, linked));
        }

        // 2d. DeepSeek Harness (`~/.dsh/storages/session_projcache/sessions/*.json`)
        let dsh_cache_dir = resolve_dsh_home(home_dir)
            .join("storages")
            .join("session_projcache")
            .join("sessions");
        if let Ok(rd) = fs::read_dir(&dsh_cache_dir) {
            let mut seen_dsh: HashSet<String> = HashSet::new();
            for entry in rd.flatten() {
                let fp = entry.path();
                if fp.extension().and_then(|s| s.to_str()) != Some("json") || !fp.is_file() {
                    continue;
                }
                if let Some(mut parsed) =
                    load_cached(&fp, &mut scanned_files, &mut cache_hits, |p| {
                        parse_dsh_projcache_file(p, home_dir)
                    })
                {
                    if !seen_dsh.insert(parsed.session_id.clone()) {
                        continue;
                    }
                    let key = ("dsh".to_owned(), parsed.session_id.clone());
                    let linked = apply_anix_acp_link(&anix_acp_links, &key, &mut parsed);
                    covered_external_keys.insert(key);
                    external_sessions.push((parsed, linked));
                }
            }
        }
    }

    // 3. Combine deduplicated sessions:
    //    - Include every external session (when `include_external == true`)
    //    - Include every Anix session NOT already covered by an external transcript
    let mut final_sessions: Vec<(ParsedSessionFile, Option<String>)> = external_sessions;
    for (meta, parsed_opt) in anix_sessions {
        let Some(parsed) = parsed_opt else {
            continue;
        };
        if include_external
            && let Some(ref prof) = meta.acp_profile
            && let Some(ref ext_id) = meta.acp_session_id
            && covered_external_keys
                .contains(&(normalize_backend_name(prof), ext_id.trim().to_owned()))
        {
            continue;
        }
        final_sessions.push((parsed, Some(meta.id)));
    }

    // 4. Aggregate totals, daily time-series, 53-week activity calendar, backend/model breakdowns,
    // and top sessions in a single pass.
    let calendar_cutoff_secs = now_secs.saturating_sub(371 * 86_400);
    let mut totals = UsageBucket::default();
    let mut daily_map: BTreeMap<String, DailyUsagePoint> = BTreeMap::new();
    let mut calendar_map: BTreeMap<String, CalendarDayPoint> = BTreeMap::new();
    let mut backend_map: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut model_map: BTreeMap<(String, String), UsageBucket> = BTreeMap::new();
    let mut session_ranks: Vec<SessionUsageRank> = Vec::new();
    let mut all_active_days: BTreeSet<i64> = BTreeSet::new();

    for (sess, anix_sid) in final_sessions {
        let mut sess_bucket = UsageBucket::default();
        let mut sess_models: HashSet<String> = HashSet::new();
        let mut sess_latest_ts = 0i64;
        let mut sess_last_model: Option<String> = None;

        for turn in &sess.turns {
            let ts = if turn.unix_secs > 0 {
                turn.unix_secs
            } else {
                sess.updated_unix
            };
            let in_range =
                cutoff_secs.is_none_or(|cut| turn.unix_secs <= 0 || turn.unix_secs >= cut);
            let in_calendar = ts >= calendar_cutoff_secs && ts > 0;
            if !in_range && !in_calendar {
                continue;
            }
            let model_name = if turn.model.trim().is_empty() {
                "unknown".to_owned()
            } else {
                turn.model.trim().to_owned()
            };
            let cost_usd = estimate_turn_cost_usd(
                &model_name,
                &turn.usage,
                turn.unix_secs,
                &models_file,
                &models_cache,
            );
            let turn_tot = turn
                .usage
                .input_tokens
                .saturating_add(turn.usage.output_tokens);

            if in_calendar && turn_tot > 0 {
                let day_num = ts.div_euclid(86_400);
                all_active_days.insert(day_num);
                let day_str = unix_secs_to_date(ts);
                let cal = calendar_map
                    .entry(day_str.clone())
                    .or_insert_with(|| CalendarDayPoint {
                        date: day_str,
                        tokens: 0,
                        cost_usd: 0.0,
                        turns: 0,
                    });
                cal.tokens = cal.tokens.saturating_add(turn_tot);
                if cost_usd.is_finite() && cost_usd > 0.0 {
                    cal.cost_usd += cost_usd;
                }
                cal.turns = cal.turns.saturating_add(1);
            }

            if !in_range {
                continue;
            }

            sess_bucket.add_turn(&turn.usage, cost_usd);
            totals.add_turn(&turn.usage, cost_usd);
            backend_map
                .entry(sess.backend.clone())
                .or_default()
                .add_turn(&turn.usage, cost_usd);
            model_map
                .entry((model_name.clone(), sess.backend.clone()))
                .or_default()
                .add_turn(&turn.usage, cost_usd);
            sess_models.insert(model_name.clone());
            sess_last_model = Some(model_name.clone());

            if ts > sess_latest_ts {
                sess_latest_ts = ts;
            }
            if ts > 0 {
                let day_num = ts.div_euclid(86_400);
                all_active_days.insert(day_num);
                let day_str = unix_secs_to_date(ts);
                let point = daily_map
                    .entry(day_str.clone())
                    .or_insert_with(|| DailyUsagePoint {
                        date: day_str,
                        totals: UsageBucket::default(),
                        by_backend: BTreeMap::new(),
                        by_model: BTreeMap::new(),
                    });
                point.totals.add_turn(&turn.usage, cost_usd);
                *point.by_backend.entry(sess.backend.clone()).or_insert(0) += turn_tot;
                *point.by_model.entry(model_name).or_insert(0) += turn_tot;
            }
        }

        if sess_bucket.turns == 0 {
            continue;
        }
        let is_aggregate = sess.session_id.starts_with("__aggregate:");
        if !is_aggregate {
            sess_bucket.sessions = 1;
            totals.sessions = totals.sessions.saturating_add(1);
            if let Some(b) = backend_map.get_mut(&sess.backend) {
                b.sessions = b.sessions.saturating_add(1);
            }
            for m in sess_models {
                if let Some(mb) = model_map.get_mut(&(m, sess.backend.clone())) {
                    mb.sessions = mb.sessions.saturating_add(1);
                }
            }
            let upd_ts = if sess_latest_ts > 0 {
                sess_latest_ts
            } else {
                sess.updated_unix
            };
            session_ranks.push(SessionUsageRank {
                id: sess.session_id,
                anix_session_id: anix_sid,
                title: sess.title,
                backend: sess.backend,
                model: sess_last_model,
                cwd: sess.cwd,
                updated_at: if upd_ts > 0 {
                    unix_secs_to_rfc3339(upd_ts)
                } else {
                    String::new()
                },
                usage: sess_bucket,
            });
        }
    }

    let mut by_backend: Vec<NamedUsageBucket> = backend_map
        .into_iter()
        .map(|(name, usage)| NamedUsageBucket { name, usage })
        .collect();
    by_backend.sort_by_key(|a| std::cmp::Reverse(a.usage.total_tokens()));

    let mut by_model: Vec<ModelUsageBucket> = model_map
        .into_iter()
        .map(|((model, backend), usage)| ModelUsageBucket {
            model,
            backend,
            usage,
        })
        .collect();
    by_model.sort_by_key(|a| std::cmp::Reverse(a.usage.total_tokens()));

    session_ranks.sort_by_key(|a| std::cmp::Reverse(a.usage.total_tokens()));
    session_ranks.truncate(25);

    let (current_streak, longest_streak) = compute_streaks(&all_active_days, now_secs / 86_400);

    NodeUsageStats {
        node_id: node_id.to_owned(),
        generated_at: now_rfc3339(),
        range_days,
        include_external,
        usd_to_cny,
        totals,
        daily: daily_map.into_values().collect(),
        calendar_daily: calendar_map.into_values().collect(),
        by_backend,
        by_model,
        top_sessions: session_ranks,
        active_days: all_active_days.len() as u32,
        current_streak,
        longest_streak,
        scanned_files,
        cache_hits,
    }
}

fn normalize_backend_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" => "agy".to_owned(),
        "codex" | "codex-cli" => "codex".to_owned(),
        "claude" | "claude-code" => "claude".to_owned(),
        "dsh" | "deepseek-harness" => "dsh".to_owned(),
        "gemini" => "gemini".to_owned(),
        other if !other.is_empty() => other.to_owned(),
        _ => "anix".to_owned(),
    }
}

fn estimate_turn_cost_usd(
    model: &str,
    usage: &TokenUsage,
    unix_secs: i64,
    models_file: &ModelsFile,
    models_cache: &ModelsCacheFile,
) -> f64 {
    if let Some(c) = usage.cost.filter(|v| v.is_finite() && *v >= 0.0) {
        return c;
    }
    // 1. User-configured `models.toml` rule (converted to USD if priced in CNY/etc.)
    if let Some(entry) = models_file.entry(None, model)
        && let Some(ref price) = entry.price
        && let Some(eval) = price.evaluate_turn(usage, unix_secs, None, false)
        && eval.total.is_finite()
        && eval.total >= 0.0
    {
        if eval.currency.eq_ignore_ascii_case("USD") {
            return eval.total;
        }
        let empty_fx = BTreeMap::new();
        if let Some((usd, _)) = convert_currency(
            eval.total,
            &eval.currency,
            "USD",
            &models_file.fx_rates,
            &empty_fx,
        ) {
            return usd;
        }
    }
    // 2. Cached `/models` pricing (USD per 1M tokens)
    if let Some(p) = models_cache
        .find_model(None, model)
        .and_then(|m| m.pricing.as_ref())
        && let (Some(in_rate), Some(out_rate)) = (p.input, p.output)
    {
        let cached = usage.cached_tokens.unwrap_or(0);
        let write = usage.cache_write_tokens.unwrap_or(0);
        let uncached = usage
            .input_tokens
            .saturating_sub(cached)
            .saturating_sub(write);
        let cache_read_rate = p.cache_read.unwrap_or(in_rate * 0.1);
        let cache_write_rate = p.cache_write.unwrap_or(in_rate * 1.25);
        return (uncached as f64 * in_rate
            + cached as f64 * cache_read_rate
            + write as f64 * cache_write_rate
            + usage.output_tokens as f64 * out_rate)
            / 1_000_000.0;
    }
    // 3. Built-in reference USD / 1M-token rates for standard frontier models
    let (in_rate, cache_read_rate, out_rate) = fallback_reference_usd_per_1m(model);
    if in_rate <= 0.0 && out_rate <= 0.0 {
        return 0.0;
    }
    let cached = usage.cached_tokens.unwrap_or(0);
    let write = usage.cache_write_tokens.unwrap_or(0);
    let uncached = usage
        .input_tokens
        .saturating_sub(cached)
        .saturating_sub(write);
    let cache_write_rate = in_rate * 1.25;
    (uncached as f64 * in_rate
        + cached as f64 * cache_read_rate
        + write as f64 * cache_write_rate
        + usage.output_tokens as f64 * out_rate)
        / 1_000_000.0
}

fn fallback_reference_usd_per_1m(model: &str) -> (f64, f64, f64) {
    let m = model.trim().to_ascii_lowercase();
    if m.contains("claude") {
        if m.contains("opus") {
            return (15.0, 1.5, 75.0);
        }
        if m.contains("haiku") {
            return (0.8, 0.08, 4.0);
        }
        return (3.0, 0.3, 15.0);
    }
    if m.contains("gemini") {
        if m.contains("flash") || m.contains("lite") {
            return (0.3, 0.03, 2.5);
        }
        return (1.25, 0.125, 10.0);
    }
    if m.contains("gpt-6") || m.contains("gpt-5") || m.contains("codex") {
        if m.contains("mini") || m.contains("nano") {
            return (0.25, 0.025, 2.0);
        }
        return (1.25, 0.125, 10.0);
    }
    if m.contains("deepseek") {
        if m.contains("flash") {
            return (0.14, 0.014, 0.28);
        }
        return (0.27, 0.07, 1.10);
    }
    (0.0, 0.0, 0.0)
}

fn parse_native_wal_file(path: &Path, meta: &SessionMeta) -> Option<ParsedSessionFile> {
    let file = File::open(path).ok()?;
    let mut turns = Vec::new();
    let default_model = meta.model.clone().unwrap_or_else(|| "anix".to_owned());
    let mut latest = parse_rfc3339_unix(&meta.updated_at).unwrap_or(0);

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("\"usage\"") {
            continue;
        }
        let Ok(WalEvent::Message {
            ts, usage: Some(u), ..
        }) = serde_json::from_str::<WalEvent>(trimmed)
        else {
            continue;
        };
        if u.input_tokens == 0 && u.output_tokens == 0 {
            continue;
        }
        let unix_secs = parse_rfc3339_unix(&ts).unwrap_or(latest);
        if unix_secs > latest {
            latest = unix_secs;
        }
        turns.push(ParsedTurn {
            unix_secs,
            model: default_model.clone(),
            usage: u,
        });
    }
    if turns.is_empty() {
        return None;
    }
    Some(ParsedSessionFile {
        session_id: meta.id.clone(),
        title: meta.title.clone(),
        backend: "anix".to_owned(),
        cwd: Some(meta.cwd.display().to_string()),
        updated_unix: latest,
        turns,
    })
}

fn parse_acp_bridge_file(
    path: &Path,
    meta: &SessionMeta,
    backend: &str,
) -> Option<ParsedSessionFile> {
    let file = File::open(path).ok()?;
    let mut turns = Vec::new();
    let mut cur_model = meta.model.clone().unwrap_or_else(|| backend.to_owned());
    let mut latest = parse_rfc3339_unix(&meta.updated_at).unwrap_or(0);

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || (!trimmed.contains("\"bridge_started\"") && !trimmed.contains("\"prompt_done\""))
        {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match v.get("event").and_then(Value::as_str) {
            Some("bridge_started") => {
                if let Some(m) = v.get("model").and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    cur_model = m.trim().to_owned();
                }
            }
            Some("prompt_done") => {
                if let Some(m) = v.get("model").and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    cur_model = m.trim().to_owned();
                }
                if let Some(u) = v.get("usage").and_then(parse_acp_usage_value) {
                    let unix_secs = v
                        .get("ts")
                        .and_then(Value::as_str)
                        .and_then(parse_rfc3339_unix)
                        .unwrap_or(latest);
                    if unix_secs > latest {
                        latest = unix_secs;
                    }
                    turns.push(ParsedTurn {
                        unix_secs,
                        model: cur_model.clone(),
                        usage: u,
                    });
                }
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        return None;
    }
    Some(ParsedSessionFile {
        session_id: meta
            .acp_session_id
            .clone()
            .unwrap_or_else(|| meta.id.clone()),
        title: meta.title.clone(),
        backend: backend.to_owned(),
        cwd: Some(meta.cwd.display().to_string()),
        updated_unix: latest,
        turns,
    })
}

fn parse_agy_transcript_file(
    path: &Path,
    conv_id: &str,
    brain_dir: &Path,
) -> Option<ParsedSessionFile> {
    let file = File::open(path).ok()?;
    let mut turns = Vec::new();
    let mut first_user: Option<String> = None;
    let mut latest = file_mtime_secs(path);

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_resp = trimmed.contains("\"PLANNER_RESPONSE\"");
        let is_user = first_user.is_none() && trimmed.contains("\"USER_INPUT\"");
        if !is_resp && !is_user {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") if first_user.is_none() => {
                if let Some(c) = v.get("content").and_then(Value::as_str)
                    && let Some(clean) = clean_prompt_title(c)
                {
                    first_user = Some(clean);
                }
            }
            Some("PLANNER_RESPONSE") => {
                let in_tok = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cache_tok = v
                    .get("cache_read_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let out_tok = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                if in_tok == 0 && cache_tok == 0 && out_tok == 0 {
                    continue;
                }
                let raw_m = v.get("model").and_then(Value::as_str).unwrap_or("agy");
                let (base_model, _) = split_agy_model_and_effort(raw_m);
                let unix_secs = v
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_unix)
                    .unwrap_or(latest);
                if unix_secs > latest {
                    latest = unix_secs;
                }
                turns.push(ParsedTurn {
                    unix_secs,
                    model: base_model,
                    usage: TokenUsage {
                        input_tokens: in_tok.saturating_add(cache_tok),
                        output_tokens: out_tok,
                        cached_tokens: (cache_tok > 0).then_some(cache_tok),
                        cache_write_tokens: None,
                        reasoning_tokens: None,
                        cost: None,
                    },
                });
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        return None;
    }
    let meta_title = fs::read_to_string(brain_dir.join("metadata.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            v.get("title")
                .or_else(|| v.get("summary"))
                .and_then(Value::as_str)
                .map(truncate_title)
        })
        .filter(|s| !s.is_empty());
    let title = meta_title
        .or(first_user)
        .unwrap_or_else(|| conv_id.to_owned());

    Some(ParsedSessionFile {
        session_id: conv_id.to_owned(),
        title,
        backend: "agy".to_owned(),
        cwd: None,
        updated_unix: latest,
        turns,
    })
}

fn parse_codex_rollout_file(path: &Path) -> Option<ParsedSessionFile> {
    let reader = open_maybe_zstd_reader(path).ok()?;
    let raw_stem = path.file_name()?.to_str()?;
    let mut session_id = raw_stem
        .strip_suffix(".jsonl.zst")
        .or_else(|| raw_stem.strip_suffix(".jsonl"))
        .unwrap_or(raw_stem)
        .to_owned();
    let mut cwd: Option<String> = None;
    let mut cur_model = "codex".to_owned();
    let mut first_prompt: Option<String> = None;
    let mut latest = file_mtime_secs(path);
    let mut turns: Vec<ParsedTurn> = Vec::new();
    // Codex emits cumulative `total_token_usage` on every `token_count` event; compute deltas from
    // `total_token_usage` so duplicate/intermediate `token_count` frames never double-count!
    let mut prev_total = (0u64, 0u64, 0u64, 0u64, 0u64);

    for line in reader.lines().map_while(Result::ok) {
        if line.len() > 512 * 1024 {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let want = trimmed.contains("\"session_meta\"")
            || trimmed.contains("\"turn_context\"")
            || trimmed.contains("\"token_count\"")
            || (first_prompt.is_none() && trimmed.contains("\"response_item\""));
        if !want {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(pl) = v.get("payload") else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(sid) = pl
                    .get("id")
                    .or_else(|| pl.get("session_id"))
                    .and_then(Value::as_str)
                    && !sid.is_empty()
                {
                    session_id = sid.to_owned();
                }
                if cwd.is_none()
                    && let Some(c) = pl.get("cwd").and_then(Value::as_str)
                    && !c.trim().is_empty()
                {
                    cwd = Some(
                        c.trim()
                            .strip_prefix(r"\\?\")
                            .unwrap_or(c.trim())
                            .to_owned(),
                    );
                }
            }
            Some("turn_context") => {
                if let Some(m) = pl.get("model").and_then(Value::as_str)
                    && !m.trim().is_empty()
                {
                    cur_model = m.trim().to_owned();
                }
            }
            Some("response_item")
                if first_prompt.is_none()
                    && pl.get("type").and_then(Value::as_str) == Some("message")
                    && pl.get("role").and_then(Value::as_str) == Some("user") =>
            {
                if let Some(arr) = pl.get("content").and_then(Value::as_array) {
                    for b in arr {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            let s = t.trim();
                            if !s.is_empty()
                                && !s.starts_with('<')
                                && !s.starts_with("# AGENTS.md")
                                && let Some(clean) = clean_prompt_title(s)
                            {
                                first_prompt = Some(clean);
                                break;
                            }
                        }
                    }
                }
            }
            Some("event_msg") if pl.get("type").and_then(Value::as_str) == Some("token_count") => {
                let Some(tot) = pl
                    .get("info")
                    .and_then(|i| i.get("total_token_usage"))
                    .and_then(parse_acp_usage_value)
                else {
                    continue;
                };
                let cur_tuple = (
                    tot.input_tokens,
                    tot.output_tokens,
                    tot.cached_tokens.unwrap_or(0),
                    tot.cache_write_tokens.unwrap_or(0),
                    tot.reasoning_tokens.unwrap_or(0),
                );
                let d_in = cur_tuple.0.saturating_sub(prev_total.0);
                let d_out = cur_tuple.1.saturating_sub(prev_total.1);
                let d_cached = cur_tuple.2.saturating_sub(prev_total.2);
                let d_write = cur_tuple.3.saturating_sub(prev_total.3);
                let d_reason = cur_tuple.4.saturating_sub(prev_total.4);
                prev_total = (
                    prev_total.0.max(cur_tuple.0),
                    prev_total.1.max(cur_tuple.1),
                    prev_total.2.max(cur_tuple.2),
                    prev_total.3.max(cur_tuple.3),
                    prev_total.4.max(cur_tuple.4),
                );
                if d_in == 0 && d_out == 0 {
                    continue;
                }
                let unix_secs = v
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_unix)
                    .unwrap_or(latest);
                if unix_secs > latest {
                    latest = unix_secs;
                }
                turns.push(ParsedTurn {
                    unix_secs,
                    model: cur_model.clone(),
                    usage: TokenUsage {
                        input_tokens: d_in,
                        output_tokens: d_out,
                        cached_tokens: (d_cached > 0).then_some(d_cached),
                        cache_write_tokens: (d_write > 0).then_some(d_write),
                        reasoning_tokens: (d_reason > 0).then_some(d_reason),
                        cost: None,
                    },
                });
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        return None;
    }
    Some(ParsedSessionFile {
        session_id: session_id.clone(),
        title: first_prompt.unwrap_or(session_id),
        backend: "codex".to_owned(),
        cwd,
        updated_unix: latest,
        turns,
    })
}

fn parse_claude_transcript_file(path: &Path) -> Option<ParsedSessionFile> {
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
    let mut latest = file_mtime_secs(path);
    // Claude Code emits multiple JSONL rows with the same `message.id` (thinking / text / tool_use
    // blocks). Keep the highest-token (final) usage snapshot per `message.id` to avoid either
    // double-counting OR locking in an early partial streaming chunk.
    let mut msg_id_to_idx: HashMap<String, usize> = HashMap::new();
    let mut turns: Vec<ParsedTurn> = Vec::new();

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
                    && let Some(clean) = clean_prompt_title(t)
                {
                    custom_title = Some(clean);
                }
                continue;
            }
            Some("ai-title") => {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str)
                    && let Some(clean) = clean_prompt_title(t)
                {
                    ai_title = Some(clean);
                }
                continue;
            }
            Some("last-prompt") => {
                if let Some(t) = v.get("lastPrompt").and_then(Value::as_str)
                    && let Some(clean) = clean_prompt_title(t)
                {
                    last_prompt = Some(clean);
                }
                continue;
            }
            Some("user")
                if first_user.is_none()
                    && v.get("isMeta").and_then(Value::as_bool) != Some(true) =>
            {
                if let Some(raw_text) = extract_claude_user_text(&v)
                    && let Some(clean) = clean_prompt_title(&raw_text)
                {
                    first_user = Some(clean);
                }
            }
            _ => {}
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        let Some(u) = msg.get("usage").and_then(parse_acp_usage_value) else {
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
            .and_then(parse_rfc3339_unix)
            .unwrap_or(latest);
        if unix_secs > latest {
            latest = unix_secs;
        }
        let turn = ParsedTurn {
            unix_secs,
            model,
            usage: u,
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
    if turns.is_empty() {
        return None;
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
        .or(first_user)
        .or(last_prompt)
        .unwrap_or_else(|| {
            if is_subagent {
                format!("Claude subagent ({file_stem})")
            } else {
                session_id
            }
        });
    Some(ParsedSessionFile {
        session_id: effective_id,
        title: effective_title,
        backend: "claude".to_owned(),
        cwd,
        updated_unix: latest,
        turns,
    })
}

/// Parse `~/.claude/stats-cache.json` to recover historical Claude Code token usage whose raw
/// `.jsonl` transcripts were purged by Claude Code's periodic cleanup.
///
/// In Claude Code's `stats-cache.json`, `dailyModelTokens` records per-day `(input + output)`
/// weights per model while `modelUsage[model]` holds the full breakdown (`inputTokens`,
/// `outputTokens`, `cacheReadInputTokens`, `cacheCreationInputTokens`). We allocate each model's
/// full token breakdown proportionally across its active dates so daily trends, calendar heatmap,
/// model leaderboard, and cache efficiency stay faithful to the original totals.
fn parse_claude_stats_cache_file(path: &Path) -> Option<ParsedSessionFile> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let model_usage = v.get("modelUsage").and_then(Value::as_object)?;
    let daily_arr = v.get("dailyModelTokens").and_then(Value::as_array)?;

    // Gather per-model daily weights: model -> Vec<(unix_secs_noon, weight)>
    let mut model_days: HashMap<String, Vec<(i64, u64)>> = HashMap::new();
    let mut latest = file_mtime_secs(path);
    for day_entry in daily_arr {
        let Some(date_str) = day_entry.get("date").and_then(Value::as_str) else {
            continue;
        };
        let Some(unix_secs) = parse_rfc3339_unix(&format!("{date_str}T12:00:00Z")) else {
            continue;
        };
        if unix_secs > latest {
            latest = unix_secs;
        }
        let Some(by_m) = day_entry.get("tokensByModel").and_then(Value::as_object) else {
            continue;
        };
        for (model, val) in by_m {
            let w = val.as_u64().unwrap_or(0);
            if w > 0 {
                model_days
                    .entry(model.clone())
                    .or_default()
                    .push((unix_secs, w));
            }
        }
    }

    let fallback_ts = v
        .get("lastComputedDate")
        .and_then(Value::as_str)
        .and_then(|d| parse_rfc3339_unix(&format!("{d}T12:00:00Z")))
        .unwrap_or(latest);

    let mut turns = Vec::new();
    for (model, mu) in model_usage {
        let uncached_in = mu.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
        let out_tok = mu.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read = mu
            .get("cacheReadInputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write = mu
            .get("cacheCreationInputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total_in = uncached_in
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        if total_in == 0 && out_tok == 0 {
            continue;
        }

        let days = model_days.get(model).cloned().unwrap_or_default();
        let weight_sum: u64 = days.iter().map(|(_, w)| *w).sum();
        if days.is_empty() || weight_sum == 0 {
            turns.push(ParsedTurn {
                unix_secs: fallback_ts,
                model: model.clone(),
                usage: TokenUsage {
                    input_tokens: total_in,
                    output_tokens: out_tok,
                    cached_tokens: (cache_read > 0).then_some(cache_read),
                    cache_write_tokens: (cache_write > 0).then_some(cache_write),
                    reasoning_tokens: None,
                    cost: None,
                },
            });
            continue;
        }

        let mut rem_in = total_in;
        let mut rem_out = out_tok;
        let mut rem_cr = cache_read;
        let mut rem_cw = cache_write;
        for (idx, (day_ts, w)) in days.iter().enumerate() {
            let is_last = idx + 1 == days.len();
            let frac = (*w as f64) / (weight_sum as f64);
            let d_in = if is_last {
                rem_in
            } else {
                ((total_in as f64) * frac).round().min(rem_in as f64) as u64
            };
            let d_out = if is_last {
                rem_out
            } else {
                ((out_tok as f64) * frac).round().min(rem_out as f64) as u64
            };
            let d_cr = if is_last {
                rem_cr
            } else {
                ((cache_read as f64) * frac).round().min(rem_cr as f64) as u64
            };
            let d_cw = if is_last {
                rem_cw
            } else {
                ((cache_write as f64) * frac).round().min(rem_cw as f64) as u64
            };
            rem_in = rem_in.saturating_sub(d_in);
            rem_out = rem_out.saturating_sub(d_out);
            rem_cr = rem_cr.saturating_sub(d_cr);
            rem_cw = rem_cw.saturating_sub(d_cw);
            if d_in == 0 && d_out == 0 {
                continue;
            }
            turns.push(ParsedTurn {
                unix_secs: *day_ts,
                model: model.clone(),
                usage: TokenUsage {
                    input_tokens: d_in,
                    output_tokens: d_out,
                    cached_tokens: (d_cr > 0).then_some(d_cr),
                    cache_write_tokens: (d_cw > 0).then_some(d_cw),
                    reasoning_tokens: None,
                    cost: None,
                },
            });
        }
    }

    if turns.is_empty() {
        return None;
    }
    Some(ParsedSessionFile {
        session_id: "__aggregate:claude-stats-cache".to_owned(),
        title: "Claude Code historical archive".to_owned(),
        backend: "claude".to_owned(),
        cwd: None,
        updated_unix: latest,
        turns,
    })
}

fn load_claude_json_cached(
    home_dir: &Path,
    scanned_files: &mut usize,
    cache_hits: &mut usize,
) -> Vec<ParsedSessionFile> {
    let claude_json = home_dir.join(".claude.json");
    let Some(claude_sig) = file_sig(&claude_json) else {
        return Vec::new();
    };
    let history_path = home_dir.join(".claude/history.jsonl");
    let history_sig = file_sig(&history_path);
    *scanned_files += 1;

    if let Ok(guard) = CLAUDE_JSON_CACHE.lock()
        && let Some(entry) = guard.get(&claude_json)
        && entry.claude_sig == claude_sig
        && entry.history_sig == history_sig
    {
        *cache_hits += 1;
        return entry.sessions.clone();
    }

    let sessions = parse_claude_json_projects(&claude_json, &history_path);
    if let Ok(mut guard) = CLAUDE_JSON_CACHE.lock() {
        guard.insert(
            claude_json,
            CachedClaudeJsonEntry {
                claude_sig,
                history_sig,
                sessions: sessions.clone(),
            },
        );
    }
    sessions
}

fn parse_claude_json_projects(claude_json: &Path, history_path: &Path) -> Vec<ParsedSessionFile> {
    let Ok(raw) = fs::read_to_string(claude_json) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(projects) = v.get("projects").and_then(Value::as_object) else {
        return Vec::new();
    };

    // Index `~/.claude/history.jsonl` by both `sessionId` (exact match) and `project` path
    // (fallback) so recovered sessions get real timestamps and titles.
    let mut by_sid: HashMap<String, (i64, String)> = HashMap::new();
    let mut by_proj: HashMap<String, (i64, String)> = HashMap::new();
    if let Ok(hf) = File::open(history_path) {
        for line in BufReader::new(hf).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(hv) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(raw_ts) = hv.get("timestamp").and_then(Value::as_i64) else {
                continue;
            };
            let ts = if raw_ts > 1_000_000_000_000 {
                raw_ts / 1000
            } else {
                raw_ts
            };
            if ts <= 0 {
                continue;
            }
            let disp = hv
                .get("display")
                .and_then(Value::as_str)
                .map(truncate_title)
                .unwrap_or_default();
            if let Some(sid) = hv
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let entry = by_sid.entry(sid.to_owned()).or_insert((0, String::new()));
                if ts >= entry.0 {
                    entry.0 = ts;
                    if !disp.is_empty() {
                        entry.1 = disp.clone();
                    }
                }
            }
            if let Some(proj) = hv
                .get("project")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let entry = by_proj.entry(proj.to_owned()).or_insert((0, String::new()));
                if ts >= entry.0 {
                    entry.0 = ts;
                    if !disp.is_empty() {
                        entry.1 = disp;
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for (proj_path, pv) in projects {
        let Some(obj) = pv.as_object() else {
            continue;
        };
        let sid = obj
            .get("lastSessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("claude-proj:{proj_path}"));

        let hist_hit = by_sid.get(&sid).or_else(|| by_proj.get(proj_path)).cloned();
        let (unix_secs, hist_title) = hist_hit.unwrap_or((0, String::new()));
        // Skip entries with no recoverable timestamp so we don't fabricate fake dates.
        if unix_secs <= 0 {
            continue;
        }

        let mut turns = Vec::new();
        if let Some(model_map) = obj.get("lastModelUsage").and_then(Value::as_object) {
            for (model, mv) in model_map {
                let uncached = mv.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
                let out_tok = mv.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
                let cache_read = mv
                    .get("cacheReadInputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_write = mv
                    .get("cacheCreationInputTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let total_in = uncached
                    .saturating_add(cache_read)
                    .saturating_add(cache_write);
                if total_in == 0 && out_tok == 0 {
                    continue;
                }
                let cost = mv
                    .get("costUSD")
                    .and_then(Value::as_f64)
                    .filter(|c| c.is_finite() && *c > 0.0);
                turns.push(ParsedTurn {
                    unix_secs,
                    model: model.clone(),
                    usage: TokenUsage {
                        input_tokens: total_in,
                        output_tokens: out_tok,
                        cached_tokens: (cache_read > 0).then_some(cache_read),
                        cache_write_tokens: (cache_write > 0).then_some(cache_write),
                        reasoning_tokens: None,
                        cost,
                    },
                });
            }
        }
        if turns.is_empty() {
            let uncached = obj
                .get("lastTotalInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let out_tok = obj
                .get("lastTotalOutputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read = obj
                .get("lastTotalCacheReadInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_write = obj
                .get("lastTotalCacheCreationInputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_in = uncached
                .saturating_add(cache_read)
                .saturating_add(cache_write);
            if total_in == 0 && out_tok == 0 {
                continue;
            }
            let cost = obj
                .get("lastCost")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c > 0.0);
            turns.push(ParsedTurn {
                unix_secs,
                model: "claude".to_owned(),
                usage: TokenUsage {
                    input_tokens: total_in,
                    output_tokens: out_tok,
                    cached_tokens: (cache_read > 0).then_some(cache_read),
                    cache_write_tokens: (cache_write > 0).then_some(cache_write),
                    reasoning_tokens: None,
                    cost,
                },
            });
        }

        let proj_base = Path::new(proj_path)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(proj_path);
        let title = if !hist_title.is_empty() {
            hist_title
        } else {
            proj_base.to_owned()
        };
        out.push(ParsedSessionFile {
            session_id: sid,
            title,
            backend: "claude".to_owned(),
            cwd: Some(proj_path.clone()),
            updated_unix: unix_secs,
            turns,
        });
    }
    out
}

fn parse_dsh_projcache_file(path: &Path, home_dir: &Path) -> Option<ParsedSessionFile> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let record = v.get("record")?;
    let rows = record.get("rows")?;
    let totals = rows
        .get("tokenUsage")
        .and_then(|r| r.get("val"))
        .and_then(|val| val.get("totals"))?;

    let uncached = totals
        .get("uncachedInputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = totals
        .get("cacheReadTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = totals
        .get("cacheWriteTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = totals
        .get("outputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input_total = uncached
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    if input_total == 0 && output == 0 {
        return None;
    }

    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("dsh-session")
        .to_owned();
    let cwd = record
        .get("identity")
        .and_then(|i| i.get("cwd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let title = rows
        .get("title")
        .and_then(|t| t.get("val"))
        .and_then(Value::as_str)
        .or_else(|| {
            rows.get("titleInput")
                .and_then(|t| t.get("val"))
                .and_then(|val| val.get("first"))
                .and_then(|f| f.get("text"))
                .and_then(Value::as_str)
        })
        .map(truncate_title)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| session_id.clone());

    let mtime = file_mtime_secs(path);
    let created_secs = record
        .get("identity")
        .and_then(|i| i.get("createdAt"))
        .and_then(Value::as_i64)
        .map(|ms| ms / 1000)
        .unwrap_or(mtime);
    let updated_unix = mtime.max(created_secs);

    let model = crate::import::inspect_dsh_session_telemetry(home_dir, &session_id)
        .model
        .unwrap_or_else(|| "deepseek".to_owned());

    Some(ParsedSessionFile {
        session_id,
        title,
        backend: "dsh".to_owned(),
        cwd,
        updated_unix,
        turns: vec![ParsedTurn {
            unix_secs: updated_unix,
            model,
            usage: TokenUsage {
                input_tokens: input_total,
                output_tokens: output,
                cached_tokens: (cache_read > 0).then_some(cache_read),
                cache_write_tokens: (cache_write > 0).then_some(cache_write),
                reasoning_tokens: None,
                cost: None,
            },
        }],
    })
}

fn load_codex_titles(codex_home: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(f) = File::open(codex_home.join("session_index.jsonl")) else {
        return map;
    };
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if let (Some(id), Some(name)) = (
            v.get("id").and_then(Value::as_str),
            v.get("thread_name").and_then(Value::as_str),
        ) && !id.is_empty()
            && !name.trim().is_empty()
            && !name.eq_ignore_ascii_case("Guardian review")
        {
            map.insert(id.to_owned(), truncate_title(name));
        }
    }
    map
}

fn collect_files_recursive<F>(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
    pred: F,
) where
    F: Fn(&Path) -> bool + Copy,
{
    if depth > max_depth || !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_recursive(&p, depth + 1, max_depth, out, pred);
        } else if p.is_file() && pred(&p) {
            out.push(p);
        }
    }
}

fn file_mtime_secs(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        })
}

fn truncate_title(raw: &str) -> String {
    workbench_proto::truncate_single_line(raw, 72)
}

/// Strip leading `[acp:...]` / `[sub]` / profile tags from an Anix session title and return `None`
/// for empty or generic `"New session"` placeholders so drafts never mask real session titles.
fn clean_anix_session_title(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    loop {
        if s.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("[acp:"))
            && let Some(end) = s.find(']')
        {
            s = s[end + 1..].trim_start();
            continue;
        }
        let mut stripped_tag = false;
        for tag in ["[sub]", "[codex]", "[claude]", "[agy]", "[dsh]", "[gemini]"] {
            if s.get(..tag.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(tag))
            {
                s = s[tag.len()..].trim_start();
                stripped_tag = true;
                break;
            }
        }
        if !stripped_tag {
            break;
        }
    }
    let clean = truncate_title(s);
    if clean.is_empty()
        || clean.eq_ignore_ascii_case("new session")
        || clean.eq_ignore_ascii_case("untitled")
        || clean.eq_ignore_ascii_case("untitled session")
    {
        return None;
    }
    Some(clean)
}

/// Normalize raw prompt text from external transcripts into a readable single-line title:
/// unwraps Antigravity `<USER_REQUEST>`, Anix structured prompt framing, and filters XML metadata.
fn clean_prompt_title(raw: &str) -> Option<String> {
    let unwrapped = unwrap_agy_user_request(raw);
    let body = match workbench_proto::extract_framed_prompt(&unwrapped) {
        Some((_, inner)) => inner,
        None => unwrapped,
    };
    let body = workbench_proto::strip_anix_ui_spec_prefix(&body);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Skip synthetic IDE/system XML tags (`<ide_opened_file>`, `<local-command-caveat>`,
    // `<system-reminder>`, `<CONTEXT_SUMMARY>`, etc.).
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "<ide_",
        "<local-command-",
        "<command-message>",
        "<system-reminder>",
        "<context_summary>",
        "<additional_metadata>",
        "<environment_context>",
    ] {
        if lower.starts_with(prefix) {
            return None;
        }
    }
    let clean = truncate_title(trimmed);
    (!clean.is_empty()).then_some(clean)
}

fn extract_claude_user_text(v: &Value) -> Option<String> {
    let content = v.get("message").and_then(|m| m.get("content"))?;
    if let Some(s) = content.as_str() {
        return Some(s.to_owned());
    }
    if let Some(arr) = content.as_array() {
        for block in arr {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = block.get("text").and_then(Value::as_str)
                && clean_prompt_title(t).is_some()
            {
                return Some(t.to_owned());
            }
        }
    }
    None
}

fn unix_secs_to_date(secs: i64) -> String {
    workbench_proto::unix_secs_to_date(secs)
}

fn unix_secs_to_rfc3339(secs: i64) -> String {
    workbench_proto::unix_secs_to_rfc3339(secs)
}

fn compute_streaks(active_days: &BTreeSet<i64>, today_day: i64) -> (u32, u32) {
    if active_days.is_empty() {
        return (0, 0);
    }
    let mut longest = 0u32;
    let mut run = 0u32;
    let mut prev: Option<i64> = None;
    for &day in active_days {
        if prev.is_some_and(|p| day == p + 1) {
            run += 1;
        } else {
            run = 1;
        }
        if run > longest {
            longest = run;
        }
        prev = Some(day);
    }
    let mut cur = 0u32;
    let mut probe = if active_days.contains(&today_day) {
        today_day
    } else if active_days.contains(&(today_day - 1)) {
        today_day - 1
    } else {
        return (0, longest);
    };
    while active_days.contains(&probe) {
        cur += 1;
        probe -= 1;
    }
    (cur, longest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_and_deduplicates_multi_source_usage_stats() {
        let tmp =
            std::env::temp_dir().join(format!("anix-usage-stats-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sessions_root = tmp.join("anix_sessions");

        // 1. Anix-managed ACP session wrapping an AGY conversation (should dedup against external AGY
        //    AND override external `<USER_REQUEST>` title with cleaned Anix ACP title)
        let agy_conv = "11111111-2222-3333-4444-555555555555";
        let anix_agy_dir = sessions_root.join("proj-a").join("s-anix-agy");
        fs::create_dir_all(&anix_agy_dir).unwrap();
        fs::write(
            anix_agy_dir.join("meta.json"),
            format!(
                r#"{{"id":"s-anix-agy","title":"[acp:agy] anix-agent 主仓","cwd":"/tmp","created_at":"2026-12-10T10:00:00Z","updated_at":"2026-12-10T10:05:00Z","agent_path":"/tmp/agent.md","acp_profile":"agy","acp_session_id":"{agy_conv}","active_wal":"/tmp/none","approval_policy":"ask"}}"#
            ),
        )
        .unwrap();
        fs::write(
            anix_agy_dir.join("acp-bridge.jsonl"),
            r#"{"ts":"2026-12-10T10:05:00Z","event":"prompt_done","peer":"agy","model":"gemini-4-neon","usage":{"inputTokens":1000,"cachedReadTokens":5000,"outputTokens":200,"totalTokens":6200}}"#,
        )
        .unwrap();

        // External AGY transcript for the same conv_id (has 2 turns including 1 outside anix)
        let agy_dir = tmp
            .join(".gemini/antigravity-cli/brain")
            .join(agy_conv)
            .join(".system_generated/logs");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::write(
            agy_dir.join("transcript.jsonl"),
            [
                r#"{"type":"USER_INPUT","content":"<USER_REQUEST>\nCheck usage stats\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:00:00Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":5000,"output_tokens":200}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-11T11:00:00Z","model":"gemini-4-neon-high","input_tokens":500,"cache_read_tokens":9000,"output_tokens":300}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        // 1b. Standalone external AGY transcript (no Anix ACP link): must strip `<USER_REQUEST>`
        let agy_ext_conv = "22222222-3333-4444-5555-666666666666";
        let agy_ext_dir = tmp
            .join(".gemini/antigravity-cli/brain")
            .join(agy_ext_conv)
            .join(".system_generated/logs");
        fs::create_dir_all(&agy_ext_dir).unwrap();
        fs::write(
            agy_ext_dir.join("transcript.jsonl"),
            [
                r#"{"type":"USER_INPUT","content":"<USER_REQUEST>\n排查外部对话标题\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nts\n</ADDITIONAL_METADATA>"}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-11T12:00:00Z","model":"gemini-4-neon-high","input_tokens":100,"cache_read_tokens":0,"output_tokens":50}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        // 2. External Codex rollout + imported (non-ACP) native Anix copy: imported copy MUST NOT
        //    override external Codex title or hijack `anix_session_id`.
        let anix_imp_dir = sessions_root.join("proj-a").join("s-imported-codex");
        fs::create_dir_all(&anix_imp_dir).unwrap();
        fs::write(
            anix_imp_dir.join("meta.json"),
            r#"{"id":"s-imported-codex","title":"Imported Copy Name","cwd":"/tmp","created_at":"2026-12-11T09:00:00Z","updated_at":"2026-12-11T09:10:00Z","agent_path":"/tmp/agent.md","import_source":"codex","external_session_id":"cx-thread-1","active_wal":"/tmp/none","approval_policy":"ask"}"#,
        )
        .unwrap();
        let codex_dir = tmp.join(".codex/sessions/2026/12/11");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            tmp.join(".codex/session_index.jsonl"),
            r#"{"id":"cx-thread-1","thread_name":"Codex 原生标题","updated_at":"2026-12-11T09:05:00Z"}"#,
        )
        .unwrap();
        fs::write(
            codex_dir.join("rollout-2026-12-11-cx1.jsonl"),
            [
                r#"{"timestamp":"2026-12-11T09:00:00Z","type":"session_meta","payload":{"id":"cx-thread-1","cwd":"/tmp"}}"#,
                r#"{"timestamp":"2026-12-11T09:00:01Z","type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#,
                r#"{"timestamp":"2026-12-11T09:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10000,"cached_input_tokens":6000,"output_tokens":400,"reasoning_output_tokens":100,"total_tokens":10400}}}}"#,
                r#"{"timestamp":"2026-12-11T09:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":15000,"cached_input_tokens":10000,"output_tokens":700,"reasoning_output_tokens":150,"total_tokens":15700}}}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        // 2b. External Claude transcript without `ai-title` (must extract `last-prompt` / first user, not UUID)
        let claude_dir = tmp.join(".claude/projects/demo");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("cl-uuid-1234.jsonl"),
            [
                r#"{"type":"user","sessionId":"cl-uuid-1234","cwd":"/tmp","message":{"role":"user","content":"<local-command-caveat>ignore</local-command-caveat>"}}"#,
                r#"{"type":"assistant","sessionId":"cl-uuid-1234","timestamp":"2026-12-11T10:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-5","usage":{"input_tokens":200,"output_tokens":100}}}"#,
                r#"{"type":"last-prompt","sessionId":"cl-uuid-1234","lastPrompt":"查看当前系统剩余内存"}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        // 3. External DSH projcache
        let dsh_cache = tmp.join(".dsh/storages/session_projcache/sessions");
        fs::create_dir_all(&dsh_cache).unwrap();
        fs::write(
            dsh_cache.join("session-dsh-1.json"),
            r#"{"version":7,"record":{"identity":{"createdAt":1796980000000,"cwd":"/tmp"},"rows":{"title":{"val":"DSH run"},"tokenUsage":{"val":{"totals":{"uncachedInputTokens":2000,"cacheReadTokens":8000,"cacheWriteTokens":0,"outputTokens":500}}}}}}"#,
        )
        .unwrap();

        // Full mode (`include_external = true`): AGY deduped (15500+100 in, 500+50 out), Codex (15000 in, 700 out), Claude (200 in, 100 out), DSH (10000 in, 500 out)
        let full = collect_node_usage_stats("test-node", &tmp, &sessions_root, None, true);
        assert_eq!(full.totals.input_tokens, 15_600 + 15_000 + 200 + 10_000);
        assert_eq!(full.totals.output_tokens, 550 + 700 + 100 + 500);
        assert_eq!(full.totals.cached_tokens, 14_000 + 10_000 + 8_000);
        assert_eq!(full.totals.sessions, 5);
        assert!(full.totals.cost_usd > 0.0);

        let agy_rank = full
            .top_sessions
            .iter()
            .find(|s| s.id == agy_conv)
            .expect("agy ACP session ranked");
        assert_eq!(agy_rank.anix_session_id.as_deref(), Some("s-anix-agy"));
        assert_eq!(agy_rank.title, "anix-agent 主仓");

        let agy_ext_rank = full
            .top_sessions
            .iter()
            .find(|s| s.id == agy_ext_conv)
            .expect("standalone agy session ranked");
        assert_eq!(agy_ext_rank.anix_session_id, None);
        assert_eq!(agy_ext_rank.title, "排查外部对话标题");

        let codex_rank = full
            .top_sessions
            .iter()
            .find(|s| s.id == "cx-thread-1")
            .expect("codex session ranked");
        assert_eq!(codex_rank.anix_session_id, None);
        assert_eq!(codex_rank.title, "Codex 原生标题");

        let claude_rank = full
            .top_sessions
            .iter()
            .find(|s| s.id == "cl-uuid-1234")
            .expect("claude session ranked");
        assert_eq!(claude_rank.title, "查看当前系统剩余内存");

        // Anix-only mode (`include_external = false`): only `acp-bridge.jsonl` turn (6000 in, 200 out) with clean title
        let anix_only = collect_node_usage_stats("test-node", &tmp, &sessions_root, None, false);
        assert_eq!(anix_only.totals.input_tokens, 6_000);
        assert_eq!(anix_only.totals.output_tokens, 200);
        assert_eq!(anix_only.totals.sessions, 1);
        assert_eq!(anix_only.top_sessions[0].title, "anix-agent 主仓");

        // Placeholder ACP title (`[acp:agy] New session`) must NOT override a real external title.
        assert_eq!(clean_anix_session_title("[acp:agy] New session"), None);
        assert_eq!(
            clean_anix_session_title("中文对话"),
            Some("中文对话".into())
        );
        assert_eq!(
            clean_anix_session_title("[acp:codex] [sub] 审查代码"),
            Some("审查代码".into())
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
