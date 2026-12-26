//! Read-only Tree WAL + cross-file `branch_base` inspector powering `/tree`,
//! `/inspect <node_id>`, and session resume replay (pure Layer 3 read-only consumer).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use anix_proto::provider::TokenUsage;
use anix_proto::wal::{WalEvent, WalRole};

/// Summarized node in a Tree WAL graph (for `/tree` rendering and `/inspect`).
#[derive(Debug, Clone)]
pub struct WalNodeRow {
    pub id: u64,
    pub parent_id: Option<u64>,
    pub turn_id: Option<u64>,
    pub kind: String,
    pub ts: String,
    pub preview: String,
    pub full_text: String,
    pub selectable_leaf: bool,
    pub is_head: bool,
    pub on_active_lineage: bool,
    pub tree_prefix: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Complete parsed Tree WAL view (local file nodes + optional inherited `branch_base` reference).
#[derive(Debug, Clone, Default)]
pub struct WalGraph {
    pub path: PathBuf,
    pub branch_base: Option<String>,
    pub head_id: Option<u64>,
    pub rows: Vec<WalNodeRow>,
}

/// Structured replayed conversation item shown on session resume (`-r` / `/resume`),
/// preserving exact visual parity with live streaming (user prompts, collapsed thoughts,
/// paired tool cards with outputs & exit codes, Markdown replies, and context folds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayEntry {
    User {
        text: String,
        origin: Option<workbench_proto::PromptOrigin>,
    },
    Thought {
        text: String,
    },
    Assistant {
        text: String,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
    Tool {
        name: String,
        cmd: String,
        exit_code: Option<i32>,
        output: Option<String>,
    },
    Fold {
        from_turn: u64,
        to_turn: u64,
        summary: String,
    },
    Compact {
        summary: String,
    },
}

/// Conversation rewind checkpoint corresponding to a user prompt along the active WAL lineage.
#[derive(Debug, Clone)]
pub struct RewindPoint {
    pub user_node_id: u64,
    /// Leaf node right before this user prompt (restoring here lets the user edit & resend it).
    pub before_leaf: Option<u64>,
    /// Final safe leaf node of this prompt's turn (restoring here keeps this turn & drops later ones).
    pub after_leaf: u64,
    pub ts: String,
    pub prompt_text: String,
    pub preview: String,
    pub reply_preview: Option<String>,
}

/// Estimated token usage broken down by category along the active WAL lineage (for `/context`).
#[derive(Debug, Clone, Default)]
pub struct ContextBreakdown {
    pub max_tokens: u64,
    pub total_tokens: u64,
    pub system_tokens: u64,
    pub user_tokens: u64,
    pub assistant_tokens: u64,
    pub tool_tokens: u64,
    pub fold_tokens: u64,
    pub message_count: usize,
    pub tool_count: usize,
    pub fold_count: usize,
}

/// Full untruncated detail item (thinking block or tool execution) shown in the `Ctrl+O`
/// scrollable transcript overlay.
#[derive(Debug, Clone)]
pub enum DetailEntry {
    Thought {
        ts: String,
        text: String,
    },
    Tool {
        ts: String,
        name: String,
        cmd: String,
        exit_code: Option<i32>,
        output: String,
    },
}

/// Read-only extraction of full untruncated thinking & tool execution details along the active WAL
/// lineage (powers `Ctrl+O` transcript inspection even right after `-r` / `/resume`).
pub fn load_wal_detail_entries(
    wal_path: &Path,
    active_leaf: Option<u64>,
    max_entries: usize,
) -> Vec<DetailEntry> {
    if !wal_path.is_file() {
        return Vec::new();
    }
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);
    if events.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<DetailEntry> = Vec::new();
    let mut pending_calls: HashMap<String, (String, String, String)> = HashMap::new();

    for ev in events {
        if let WalEvent::Message {
            role,
            ts,
            text,
            reasoning,
            tool_calls,
            tool_call_id,
            is_error,
            ..
        } = ev
        {
            match role {
                WalRole::Assistant => {
                    if let Some(r) = reasoning
                        && !r.trim().is_empty()
                    {
                        out.push(DetailEntry::Thought {
                            ts: ts.clone(),
                            text: r,
                        });
                    }
                    for tc in tool_calls {
                        let cmd = tc
                            .arguments
                            .get("command")
                            .or_else(|| tc.arguments.get("cmd"))
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| tc.arguments.to_string());
                        pending_calls.insert(tc.id, (tc.name, cmd, ts.clone()));
                    }
                }
                WalRole::Tool => {
                    let (name, cmd, call_ts) = tool_call_id
                        .as_ref()
                        .and_then(|id| pending_calls.remove(id))
                        .unwrap_or_else(|| ("tool".into(), "(command)".into(), ts.clone()));
                    out.push(DetailEntry::Tool {
                        ts: call_ts,
                        name,
                        cmd,
                        exit_code: Some(if is_error { 1 } else { 0 }),
                        output: text.unwrap_or_default(),
                    });
                }
                _ => {}
            }
        }
    }

    if out.len() > max_entries {
        out.drain(0..out.len() - max_entries);
    }
    out
}

/// Read-only extraction of the most recent non-empty assistant text reply along the active WAL
/// lineage (powers `/copy` even immediately after `-r` / `/resume`).
pub fn load_last_assistant_reply(wal_path: &Path, active_leaf: Option<u64>) -> Option<String> {
    if !wal_path.is_file() {
        return None;
    }
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);
    for ev in events.into_iter().rev() {
        if let WalEvent::Message {
            role: WalRole::Assistant,
            text: Some(t),
            ..
        } = ev
            && !t.trim().is_empty()
        {
            return Some(t);
        }
    }
    None
}

/// Metadata header attached to `/export` Markdown transcripts.
#[derive(Debug, Clone, Copy)]
pub struct ExportMetadata<'a> {
    pub session_id: &'a str,
    pub title: &'a str,
    pub cwd: &'a str,
    pub model: &'a str,
    pub exported_at: &'a str,
}

/// Export the active WAL lineage (crossing `branch_base` forks strictly read-only) into a clean,
/// shareable Markdown transcript with collapsible thinking and tool execution blocks.
pub fn export_wal_to_markdown(
    wal_path: &Path,
    active_leaf: Option<u64>,
    meta: ExportMetadata<'_>,
) -> Option<String> {
    if !wal_path.is_file() {
        return None;
    }
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);
    if events.is_empty() {
        return None;
    }

    let (usage, _) = load_wal_usage_summary(wal_path, active_leaf);
    let mut body = String::new();
    let mut pending_calls: HashMap<String, (String, String)> = HashMap::new();
    let mut turn_count = 0usize;

    for ev in events {
        match ev {
            WalEvent::Message {
                role,
                ts,
                text,
                reasoning,
                tool_calls,
                tool_call_id,
                is_error,
                ..
            } => match role {
                WalRole::User => {
                    let clean = unwrap_maildir_input(text.as_deref().unwrap_or(""));
                    let t = clean.trim();
                    if t.is_empty() {
                        continue;
                    }
                    turn_count += 1;
                    body.push_str(&format!("## User ({})\n\n{}\n\n", short_ts(&ts), t));
                }
                WalRole::Assistant => {
                    let clean_text = text.as_deref().unwrap_or("").trim();
                    let clean_reason = reasoning.as_deref().unwrap_or("").trim();
                    for tc in &tool_calls {
                        let cmd = tc
                            .arguments
                            .get("command")
                            .or_else(|| tc.arguments.get("cmd"))
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| tc.arguments.to_string());
                        pending_calls.insert(tc.id.clone(), (tc.name.clone(), cmd));
                    }
                    if clean_text.is_empty() && clean_reason.is_empty() {
                        continue;
                    }
                    turn_count += 1;
                    body.push_str(&format!("## Assistant ({})\n\n", short_ts(&ts)));
                    if !clean_reason.is_empty() {
                        body.push_str("<details>\n<summary>Thinking</summary>\n\n");
                        body.push_str(clean_reason);
                        body.push_str("\n\n</details>\n\n");
                    }
                    if !clean_text.is_empty() {
                        body.push_str(clean_text);
                        body.push_str("\n\n");
                    }
                }
                WalRole::Tool => {
                    let (name, cmd) = tool_call_id
                        .as_ref()
                        .and_then(|id| pending_calls.remove(id))
                        .unwrap_or_else(|| ("tool".into(), "(command)".into()));
                    let status = if is_error { "error" } else { "ok" };
                    let summary_cmd = truncate_one_line(&cmd, 96).replace('<', "&lt;");
                    let out_raw = text.unwrap_or_default();
                    let fence_lang = if out_raw.starts_with("diff --git ")
                        || (out_raw.contains("\n--- ") && out_raw.contains("\n+++ "))
                    {
                        "diff"
                    } else {
                        "text"
                    };
                    body.push_str(&format!(
                        "<details>\n<summary>Tool: <code>{}({})</code> [{}]</summary>\n\n```{}\n{}\n```\n\n</details>\n\n",
                        name,
                        summary_cmd,
                        status,
                        fence_lang,
                        out_raw.trim_end()
                    ));
                }
                WalRole::System => {}
            },
            WalEvent::Fold {
                from_turn,
                to_turn,
                summary,
                ..
            } => {
                body.push_str(&format!(
                    "> **Context Fold** (turns {from_turn}..{to_turn}): {}\n\n",
                    summary.trim()
                ));
            }
            _ => {}
        }
    }

    if turn_count == 0 {
        return None;
    }

    let heading = if meta.title.trim().is_empty() {
        meta.session_id
    } else {
        meta.title.trim()
    };
    let mut md = String::with_capacity(body.len() + 512);
    md.push_str(&format!("# {heading}\n\n"));
    md.push_str(&format!("- **Session**: `{}`\n", meta.session_id));
    if !meta.model.trim().is_empty() {
        md.push_str(&format!("- **Model**: `{}`\n", meta.model));
    }
    if !meta.cwd.trim().is_empty() {
        md.push_str(&format!("- **Directory**: `{}`\n", meta.cwd));
    }
    if let Some(leaf) = active_leaf {
        md.push_str(&format!("- **Leaf**: `#{leaf}`\n"));
    }
    if usage.input_tokens > 0 || usage.output_tokens > 0 {
        md.push_str(&format!(
            "- **Tokens**: {} in / {} out (cached: {}, reasoning: {})\n",
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_tokens.unwrap_or(0),
            usage.reasoning_tokens.unwrap_or(0)
        ));
    }
    md.push_str(&format!("- **Exported**: {}\n\n---\n\n", meta.exported_at));
    md.push_str(&body);
    Some(md)
}

/// Read-only resumed session usage & estimated active context tokens reconstructed from the WAL
/// lineage (instant fallback prior to or without `run_start` stats from `anix`).
pub fn load_wal_usage_summary(
    wal_path: &Path,
    active_leaf: Option<u64>,
) -> (TokenUsage, Option<u64>) {
    if !wal_path.is_file() {
        return (TokenUsage::default(), None);
    }
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);
    if events.is_empty() {
        return (TokenUsage::default(), None);
    }

    let mut total_usage = TokenUsage::default();
    let mut last_assistant_idx: Option<(usize, TokenUsage)> = None;
    let mut has_conversation = false;

    for (idx, ev) in events.iter().enumerate() {
        match ev {
            WalEvent::Checkpoint {
                cumulative_usage: Some(cu),
                ..
            } => {
                total_usage = *cu;
            }
            WalEvent::Message { role, usage, .. } => {
                if !matches!(role, WalRole::System) {
                    has_conversation = true;
                }
                if let Some(u) = usage {
                    total_usage.add_assign(u);
                    if matches!(role, WalRole::Assistant) {
                        last_assistant_idx = Some((idx, *u));
                    }
                }
            }
            WalEvent::Fold {
                fold_usage,
                pruned_usage,
                ..
            } => {
                if let Some(fu) = fold_usage {
                    total_usage.add_assign(fu);
                }
                if let Some(pu) = pruned_usage {
                    total_usage.add_assign(pu);
                }
            }
            _ => {}
        }
    }

    let estimate_ev_tokens = |ev: &WalEvent| -> u64 {
        match ev {
            WalEvent::Message {
                text,
                reasoning,
                tool_calls,
                ..
            } => {
                let mut bytes = text.as_deref().map(str::len).unwrap_or(0)
                    + reasoning.as_deref().map(str::len).unwrap_or(0);
                for tc in tool_calls {
                    bytes += tc.name.len() + tc.arguments.to_string().len();
                }
                ((bytes as u64) / 3).max(4)
            }
            WalEvent::RuntimeUpdate { content, .. } => ((content.len() as u64) / 3).max(4),
            WalEvent::Fold { summary, .. } => ((summary.len() as u64) / 3).max(4),
            _ => 0,
        }
    };

    let ctx_tokens = if let Some((idx, u)) = last_assistant_idx {
        let base = u.input_tokens.saturating_add(u.output_tokens);
        let tail: u64 = events[idx + 1..].iter().map(estimate_ev_tokens).sum();
        Some(base.saturating_add(tail))
    } else if has_conversation {
        Some(events.iter().map(estimate_ev_tokens).sum())
    } else {
        None
    };

    (total_usage, ctx_tokens)
}

/// Load per-turn `TokenUsage` observations (with RFC-3339 timestamps) along the active WAL lineage
/// for accurate per-turn tiered / time-scheduled / expression billing on resumed sessions.
pub fn load_wal_turn_usages(
    wal_path: &Path,
    active_leaf: Option<u64>,
    provider: Option<&str>,
    model: &str,
) -> Vec<crate::pricing::TurnUsageRecord> {
    if !wal_path.is_file() {
        return Vec::new();
    }
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);
    if events.is_empty() {
        return Vec::new();
    }

    let prov_owned = provider
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-")
        .map(ToOwned::to_owned);
    let model_owned = model.trim().to_owned();
    let mut out = Vec::new();

    for ev in &events {
        match ev {
            WalEvent::Checkpoint {
                ts,
                cumulative_usage: Some(cu),
                ..
            } => {
                // Reset prior records to checkpoint baseline so we don't double-count.
                out.clear();
                if cu.input_tokens > 0 || cu.output_tokens > 0 || cu.cost.is_some() {
                    out.push(crate::pricing::TurnUsageRecord {
                        ts_unix: crate::pricing::parse_rfc3339_unix(ts)
                            .unwrap_or_else(crate::pricing::now_unix_secs),
                        provider: prov_owned.clone(),
                        model: model_owned.clone(),
                        usage: *cu,
                        is_aggregate_baseline: true,
                    });
                }
            }
            WalEvent::Message {
                role: WalRole::Assistant,
                ts,
                usage: Some(u),
                ..
            } => {
                out.push(crate::pricing::TurnUsageRecord {
                    ts_unix: crate::pricing::parse_rfc3339_unix(ts)
                        .unwrap_or_else(crate::pricing::now_unix_secs),
                    provider: prov_owned.clone(),
                    model: model_owned.clone(),
                    usage: *u,
                    is_aggregate_baseline: false,
                });
            }
            WalEvent::Fold {
                ts,
                fold_usage,
                pruned_usage,
                ..
            } => {
                let ts_unix = crate::pricing::parse_rfc3339_unix(ts)
                    .unwrap_or_else(crate::pricing::now_unix_secs);
                if let Some(fu) = fold_usage {
                    out.push(crate::pricing::TurnUsageRecord {
                        ts_unix,
                        provider: prov_owned.clone(),
                        model: model_owned.clone(),
                        usage: *fu,
                        is_aggregate_baseline: false,
                    });
                }
                if let Some(pu) = pruned_usage {
                    out.push(crate::pricing::TurnUsageRecord {
                        ts_unix,
                        provider: prov_owned.clone(),
                        model: model_owned.clone(),
                        usage: *pu,
                        is_aggregate_baseline: true,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Read-only scan of provider-reported `usage.cost` (USD) persisted in raw WAL JSON lines.
///
/// Works seamlessly even when the linked `anix-proto` crate predates `TokenUsage.cost`.
pub fn load_wal_reported_cost(wal_path: &Path) -> Option<f64> {
    let raw = fs::read_to_string(wal_path).ok()?;
    let mut total: Option<f64> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("\"cost\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let ev_type = val.get("type").and_then(serde_json::Value::as_str);
        match ev_type {
            Some("checkpoint") => {
                if let Some(c) = val
                    .get("cumulative_usage")
                    .and_then(|u| u.get("cost"))
                    .and_then(serde_json::Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                {
                    total = Some(c);
                }
            }
            Some("message") => {
                if let Some(c) = val
                    .get("usage")
                    .and_then(|u| u.get("cost"))
                    .and_then(serde_json::Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                {
                    total = Some(total.unwrap_or(0.0) + c);
                }
            }
            Some("fold") => {
                for key in ["fold_usage", "pruned_usage"] {
                    if let Some(c) = val
                        .get(key)
                        .and_then(|u| u.get("cost"))
                        .and_then(serde_json::Value::as_f64)
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        total = Some(total.unwrap_or(0.0) + c);
                    }
                }
            }
            _ => {}
        }
    }
    total
}

/// Analyze token distribution along the active lineage of `wal_path` (strictly read-only,
/// crossing `branch_base` files cleanly) and align total to `reported_tokens` when available.
pub fn analyze_wal_context(
    wal_path: &Path,
    active_leaf: Option<u64>,
    max_tokens: u64,
    reported_tokens: Option<u64>,
) -> ContextBreakdown {
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);

    let mut sys_est = 0u64;
    let mut usr_est = 0u64;
    let mut asst_est = 0u64;
    let mut tool_est = 0u64;
    let mut fold_est = 0u64;
    let mut message_count = 0usize;
    let mut tool_count = 0usize;
    let mut fold_count = 0usize;

    for ev in &events {
        match ev {
            WalEvent::Message {
                role,
                text,
                reasoning,
                tool_calls,
                ..
            } => {
                let mut chars = text.as_deref().map(str::len).unwrap_or(0)
                    + reasoning.as_deref().map(str::len).unwrap_or(0);
                for tc in tool_calls {
                    chars += tc.name.len() + tc.arguments.to_string().len();
                }
                let est = ((chars as u64) / 3).max(4);
                match role {
                    WalRole::System => sys_est += est,
                    WalRole::User => {
                        usr_est += est;
                        message_count += 1;
                    }
                    WalRole::Assistant => {
                        asst_est += est;
                        message_count += 1;
                    }
                    WalRole::Tool => {
                        tool_est += est;
                        tool_count += 1;
                    }
                }
            }
            WalEvent::RuntimeUpdate { content, .. } => {
                sys_est += ((content.len() as u64) / 3).max(4);
            }
            WalEvent::Fold { summary, .. } => {
                fold_est += ((summary.len() as u64) / 3).max(4);
                fold_count += 1;
            }
            _ => {}
        }
    }

    let raw_sum = sys_est + usr_est + asst_est + tool_est + fold_est;
    let total_tokens = reported_tokens.unwrap_or(raw_sum);

    // Proportionally calibrate per-category estimates to match kernel's authoritative `reported_tokens`.
    let (system_tokens, user_tokens, assistant_tokens, tool_tokens, fold_tokens) =
        if raw_sum > 0 && total_tokens > 0 && reported_tokens.is_some() {
            let scale = |v: u64| ((v as u128 * total_tokens as u128) / raw_sum as u128) as u64;
            let s = scale(sys_est);
            let u = scale(usr_est);
            let a = scale(asst_est);
            let t = scale(tool_est);
            let f = total_tokens.saturating_sub(s + u + a + t);
            (s, u, a, t, f)
        } else {
            (sys_est, usr_est, asst_est, tool_est, fold_est)
        };

    ContextBreakdown {
        max_tokens: max_tokens.max(1),
        total_tokens,
        system_tokens,
        user_tokens,
        assistant_tokens,
        tool_tokens,
        fold_tokens,
        message_count,
        tool_count,
        fold_count,
    }
}

fn collect_lineage_events(
    wal_path: &Path,
    requested_leaf: Option<u64>,
    visited: &mut HashSet<(PathBuf, u64)>,
) -> Vec<WalEvent> {
    let Ok(events) = read_wal_events(wal_path) else {
        return Vec::new();
    };
    if events.is_empty() {
        return Vec::new();
    }
    let is_tree = events.last().and_then(WalEvent::id).is_some();
    if !is_tree {
        return events;
    }
    let eof_id = events.last().and_then(WalEvent::id).unwrap_or(0);
    let target = requested_leaf.unwrap_or(eof_id);
    if target == 0 {
        return Vec::new();
    }
    let canon = fs::canonicalize(wal_path).unwrap_or_else(|_| wal_path.to_path_buf());
    if !visited.insert((canon, target)) {
        return Vec::new();
    }

    let mut want = Some(target);
    let mut rev_events = Vec::new();
    let mut parent_events = Vec::new();
    for ev in events.into_iter().rev() {
        let Some(id) = ev.id() else { continue };
        if Some(id) != want {
            continue;
        }
        match &ev {
            WalEvent::SessionInit { .. } | WalEvent::Checkpoint { .. } => {
                rev_events.push(ev);
                break;
            }
            WalEvent::BranchBase { base, .. } => {
                if let Some((parent_path_s, leaf_s)) = base.rsplit_once('#')
                    && let Ok(parent_leaf) = leaf_s.parse::<u64>()
                {
                    parent_events = collect_lineage_events(
                        Path::new(parent_path_s),
                        Some(parent_leaf),
                        visited,
                    );
                }
                break;
            }
            _ => {
                want = ev.parent_id();
                rev_events.push(ev);
            }
        }
    }
    rev_events.reverse();
    parent_events.extend(rev_events);
    parent_events
}

impl WalGraph {
    /// Load and build the interactive tree graph for `wal_path` (strictly read-only, no `flock`).
    pub fn load(wal_path: &Path, active_leaf: Option<u64>) -> io::Result<Self> {
        if !wal_path.is_file() {
            return Ok(Self {
                path: wal_path.to_path_buf(),
                branch_base: None,
                head_id: None,
                rows: Vec::new(),
            });
        }

        let events = read_wal_events(wal_path)?;
        if events.is_empty() {
            return Ok(Self {
                path: wal_path.to_path_buf(),
                branch_base: None,
                head_id: None,
                rows: Vec::new(),
            });
        }

        let mut branch_base = None;
        let mut by_id: BTreeMap<u64, &WalEvent> = BTreeMap::new();
        let mut children_map: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut roots: Vec<u64> = Vec::new();
        let mut synth_id: u64 = 0;

        // First collect valid events (supporting legacy linear WALs by assigning synthetic IDs).
        let is_tree = events.last().and_then(WalEvent::id).is_some();
        let mut indexed: Vec<(u64, Option<u64>, &WalEvent)> = Vec::with_capacity(events.len());

        for ev in &events {
            if let WalEvent::BranchBase { base, .. } = ev {
                branch_base = Some(base.clone());
            }
            let (id, pid) = if is_tree {
                let id = ev.id().unwrap_or(0);
                (id, ev.parent_id())
            } else {
                let prev = if synth_id == 0 { None } else { Some(synth_id) };
                synth_id += 1;
                (synth_id, prev)
            };
            if id == 0 {
                continue;
            }
            by_id.insert(id, ev);
            indexed.push((id, pid, ev));
            if let Some(p) = pid {
                children_map.entry(p).or_default().push(id);
            } else {
                roots.push(id);
            }
        }

        let head_id = active_leaf.or_else(|| indexed.last().map(|(id, _, _)| *id));

        // Walk active lineage from `head_id` back to root.
        let mut active_set: HashSet<u64> = HashSet::new();
        let mut parent_lookup: HashMap<u64, Option<u64>> = HashMap::new();
        for &(id, pid, _) in &indexed {
            parent_lookup.insert(id, pid);
        }
        let mut cur = head_id;
        while let Some(cid) = cur {
            if !active_set.insert(cid) {
                break;
            }
            cur = parent_lookup.get(&cid).copied().flatten();
        }

        // Pre-order DFS traversal producing clean Unicode branch connectors.
        let mut rows = Vec::with_capacity(indexed.len());
        for (r_idx, &root_id) in roots.iter().enumerate() {
            let is_last_root = r_idx + 1 == roots.len();
            dfs_emit(
                root_id,
                "",
                is_last_root,
                true,
                &by_id,
                &parent_lookup,
                &children_map,
                &active_set,
                head_id,
                &mut rows,
            );
        }
        if is_tree {
            for row in &mut rows {
                if row.selectable_leaf && row.kind == "tool" {
                    row.selectable_leaf =
                        resolve_resumable_leaf_in_map(&by_id, row.id) == Some(row.id);
                }
            }
        }

        Ok(Self {
            path: wal_path.to_path_buf(),
            branch_base,
            head_id,
            rows,
        })
    }

    pub fn find_node(&self, node_id: u64) -> Option<&WalNodeRow> {
        self.rows.iter().find(|r| r.id == node_id)
    }

    /// Build chronological rewind checkpoints (each user prompt along the active lineage) for `/rewind`.
    pub fn rewind_points(&self) -> Vec<RewindPoint> {
        let lineage: Vec<&WalNodeRow> = self.rows.iter().filter(|r| r.on_active_lineage).collect();
        let mut points = Vec::new();
        for (idx, row) in lineage.iter().enumerate() {
            if row.kind != "user" {
                continue;
            }
            // Walk forward until the next user turn on this lineage to find the turn's end leaf
            // and a brief assistant reply preview.
            let mut after_leaf = row.id;
            let mut reply_preview = None;
            for next in &lineage[idx + 1..] {
                if next.kind == "user" {
                    break;
                }
                if next.selectable_leaf {
                    after_leaf = next.id;
                }
                if next.kind == "assistant" && !next.preview.is_empty() {
                    reply_preview = Some(next.preview.clone());
                }
            }
            // Validate parent as a safe `--leaf` (System / Assistant / Tool / Fold / BranchBase are valid;
            // SessionInit / Checkpoint are not).
            let before_leaf = row.parent_id.filter(|&pid| {
                self.find_node(pid)
                    .is_some_and(|p| !matches!(p.kind.as_str(), "init" | "checkpoint"))
            });
            let clean_prompt = unwrap_maildir_input(&row.full_text);
            if is_internal_checkpoint_text(&clean_prompt) {
                continue;
            }
            let preview = truncate_one_line(&clean_prompt, 72);
            points.push(RewindPoint {
                user_node_id: row.id,
                before_leaf,
                after_leaf,
                ts: row.ts.clone(),
                prompt_text: clean_prompt,
                preview,
                reply_preview,
            });
        }
        points
    }
}

/// Extract recent full-fidelity conversation entries along the active lineage (crossing
/// `branch_base` parent files read-only) for live-equivalent session resume replay.
///
/// Slices cleanly at the last `max_turns` user-prompt boundaries so thoughts, paired tool calls
/// with outputs/exit codes, Markdown replies, and folds are never chopped mid-turn.
pub fn load_recent_replay(
    wal_path: &Path,
    active_leaf: Option<u64>,
    max_turns: usize,
) -> Vec<ReplayEntry> {
    if !wal_path.is_file() || max_turns == 0 {
        return Vec::new();
    }
    let mut visited = HashSet::new();
    let events = collect_lineage_events(wal_path, active_leaf, &mut visited);
    if events.is_empty() {
        return Vec::new();
    }

    let mut entries: Vec<ReplayEntry> = Vec::new();
    let mut pending_tool_idx: HashMap<String, usize> = HashMap::new();

    for ev in events {
        match ev {
            WalEvent::Message {
                role,
                text,
                reasoning,
                tool_calls,
                tool_call_id,
                is_error,
                usage,
                ..
            } => match role {
                WalRole::User => {
                    let parsed_inputs =
                        unwrap_maildir_inputs_with_origin(text.as_deref().unwrap_or(""));
                    for (origin, clean) in parsed_inputs {
                        let t = clean.trim();
                        if !t.is_empty() {
                            if is_internal_checkpoint_text(t) {
                                entries.push(ReplayEntry::Compact {
                                    summary: "Context compacted".into(),
                                });
                            } else {
                                entries.push(ReplayEntry::User {
                                    text: t.to_owned(),
                                    origin,
                                });
                            }
                        }
                    }
                }
                WalRole::Assistant => {
                    if let Some(r) = reasoning
                        && !r.trim().is_empty()
                    {
                        entries.push(ReplayEntry::Thought { text: r });
                    }
                    if let Some(t) = text
                        && !t.trim().is_empty()
                    {
                        entries.push(ReplayEntry::Assistant {
                            text: t.trim().to_owned(),
                            input_tokens: usage.map(|u| u.input_tokens).filter(|&n| n > 0),
                            output_tokens: usage.map(|u| u.output_tokens).filter(|&n| n > 0),
                        });
                    }
                    for tc in tool_calls {
                        let cmd = tc
                            .arguments
                            .get("cmd")
                            .or_else(|| tc.arguments.get("command"))
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| tc.arguments.to_string());
                        let idx = entries.len();
                        entries.push(ReplayEntry::Tool {
                            name: tc.name,
                            cmd,
                            exit_code: None,
                            output: None,
                        });
                        pending_tool_idx.insert(tc.id, idx);
                    }
                }
                WalRole::Tool => {
                    let (rc, clean_out) =
                        parse_anchored_tool_output(text.as_deref().unwrap_or(""), is_error);
                    if let Some(idx) = tool_call_id
                        .as_ref()
                        .and_then(|id| pending_tool_idx.remove(id))
                        && let Some(ReplayEntry::Tool {
                            exit_code, output, ..
                        }) = entries.get_mut(idx)
                    {
                        *exit_code = Some(rc);
                        *output = Some(clean_out);
                    } else {
                        entries.push(ReplayEntry::Tool {
                            name: "shell".into(),
                            cmd: "(tool output)".into(),
                            exit_code: Some(rc),
                            output: Some(clean_out),
                        });
                    }
                }
                WalRole::System => {}
            },
            WalEvent::Fold {
                from_turn,
                to_turn,
                summary,
                ..
            } => {
                entries.push(ReplayEntry::Fold {
                    from_turn,
                    to_turn,
                    summary,
                });
            }
            _ => {}
        }
    }

    // Keep the last `max_turns` user-prompt turns intact (never slicing in the middle of a turn).
    let user_positions: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, ReplayEntry::User { .. }).then_some(i))
        .collect();
    if user_positions.len() > max_turns {
        let start = user_positions[user_positions.len() - max_turns];
        entries.drain(..start);
    }

    entries
}

/// Detect internal `anix` compaction checkpoint payloads persisted as synthetic `role: user`
/// messages (`<checkpoint>...</checkpoint>`) so UIs render a quiet compaction marker instead of a
/// raw user bubble.
fn is_internal_checkpoint_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<checkpoint>")
        || trimmed.starts_with("<checkpoint ")
        || trimmed.starts_with("CHECKPOINT —")
}

/// Strip `anix-core`'s `[t<turn_id>] exit=<code>\n` prefix from persisted WAL tool outputs so
/// replayed tool cards match live `wire_shell_output` verbatim.
fn parse_anchored_tool_output(raw: &str, is_error: bool) -> (i32, String) {
    let fallback_rc = if is_error { 1 } else { 0 };
    if let Some(rest) = raw.strip_prefix("[t") {
        let (first_line, body) = match rest.split_once('\n') {
            Some((l, b)) => (l, b),
            None => (rest, ""),
        };
        if let Some((_, exit_part)) = first_line.split_once("] exit=")
            && let Ok(rc) = exit_part.trim().parse::<i32>()
        {
            return (rc, body.to_owned());
        }
    }
    (fallback_rc, raw.to_owned())
}

#[allow(clippy::too_many_arguments)]
fn dfs_emit(
    id: u64,
    indent: &str,
    is_last: bool,
    is_root: bool,
    by_id: &BTreeMap<u64, &WalEvent>,
    parent_lookup: &HashMap<u64, Option<u64>>,
    children_map: &HashMap<u64, Vec<u64>>,
    active_set: &HashSet<u64>,
    head_id: Option<u64>,
    out: &mut Vec<WalNodeRow>,
) {
    let Some(&ev) = by_id.get(&id) else { return };
    let parent_id = parent_lookup.get(&id).copied().flatten();
    let tree_prefix = if is_root {
        String::new()
    } else if is_last {
        format!("{indent}└─ ")
    } else {
        format!("{indent}├─ ")
    };

    let (kind, turn_id, ts, preview, full_text, selectable_leaf, input_tokens, output_tokens) =
        summarize_event(ev);

    out.push(WalNodeRow {
        id,
        parent_id,
        turn_id,
        kind,
        ts,
        preview,
        full_text,
        selectable_leaf,
        is_head: head_id == Some(id),
        on_active_lineage: active_set.contains(&id),
        tree_prefix,
        input_tokens,
        output_tokens,
    });

    if let Some(children) = children_map.get(&id) {
        let next_indent = if is_root {
            String::new()
        } else if is_last {
            format!("{indent}   ")
        } else {
            format!("{indent}│  ")
        };
        for (idx, &child_id) in children.iter().enumerate() {
            let child_is_last = idx + 1 == children.len();
            dfs_emit(
                child_id,
                &next_indent,
                child_is_last,
                false,
                by_id,
                parent_lookup,
                children_map,
                active_set,
                head_id,
                out,
            );
        }
    }
}

type EventSummary = (
    String,
    Option<u64>,
    String,
    String,
    String,
    bool,
    Option<u64>,
    Option<u64>,
);

fn summarize_event(ev: &WalEvent) -> EventSummary {
    match ev {
        WalEvent::SessionInit { ts, session_id, .. } => {
            let s = format!("session_id={}", session_id.as_deref().unwrap_or("-"));
            (
                "init".into(),
                None,
                short_ts(ts),
                s.clone(),
                s,
                false,
                None,
                None,
            )
        }
        WalEvent::BranchBase { ts, base, .. } => {
            let s = format!("base={base}");
            (
                "fork_base".into(),
                None,
                short_ts(ts),
                truncate_one_line(&s, 72),
                s,
                true,
                None,
                None,
            )
        }
        WalEvent::Checkpoint {
            ts,
            turn_id,
            cumulative_usage,
            ..
        } => {
            let s = "compaction checkpoint".to_owned();
            (
                "checkpoint".into(),
                Some(*turn_id),
                short_ts(ts),
                s.clone(),
                s,
                false,
                cumulative_usage.map(|u| u.input_tokens),
                cumulative_usage.map(|u| u.output_tokens),
            )
        }
        WalEvent::RuntimeUpdate {
            ts,
            turn_id,
            content,
            ..
        } => (
            "update".into(),
            Some(*turn_id),
            short_ts(ts),
            truncate_one_line(content, 72),
            content.clone(),
            true,
            None,
            None,
        ),
        WalEvent::Fold {
            ts,
            from_turn,
            to_turn,
            summary,
            ..
        } => {
            let full = format!("folded turns {from_turn}..{to_turn}: {summary}");
            (
                "fold".into(),
                Some(*from_turn),
                short_ts(ts),
                truncate_one_line(&full, 72),
                full,
                true,
                None,
                None,
            )
        }
        WalEvent::Message {
            ts,
            turn_id,
            role,
            text,
            tool_calls,
            tool_call_id,
            usage,
            ..
        } => {
            let (kind, selectable) = match role {
                WalRole::System => ("system", false),
                WalRole::User => ("user", true),
                WalRole::Assistant => ("assistant", tool_calls.is_empty()),
                WalRole::Tool => ("tool", true),
            };
            let full = if !tool_calls.is_empty() {
                let calls: Vec<String> = tool_calls
                    .iter()
                    .map(|tc| format!("{}({})", tc.name, tc.arguments))
                    .collect();
                let mut s = calls.join("\n");
                if let Some(t) = text
                    && !t.trim().is_empty()
                {
                    s = format!("{t}\n{s}");
                }
                s
            } else if let Some(cid) = tool_call_id {
                format!("[{cid}]\n{}", text.as_deref().unwrap_or(""))
            } else if matches!(role, WalRole::User) {
                unwrap_maildir_input(text.as_deref().unwrap_or(""))
            } else {
                text.clone().unwrap_or_default()
            };
            (
                kind.into(),
                Some(*turn_id),
                short_ts(ts),
                truncate_one_line(&full, 72),
                full,
                selectable,
                usage.map(|u| u.input_tokens),
                usage.map(|u| u.output_tokens),
            )
        }
    }
}

/// Validate a candidate Tree WAL `--leaf` node ID against `wal_path` and walk back to the nearest
/// closed, resumable ancestor if `candidate` points to an unclosed `assistant(tool_calls)` node,
/// a partial/orphan `tool` run, an empty assistant turn, or a section header.
///
/// Mirrors `anix-core`'s `--leaf` closure rules so `anix-agent` never traps a session in an
/// `invalid --leaf ... breaks tool-call closure` restart loop after a mid-tool `SIGINT` (`Esc`).
pub fn resolve_resumable_leaf(wal_path: &Path, candidate: Option<u64>) -> Option<u64> {
    let target = candidate?;
    if !wal_path.is_file() {
        return None;
    }
    let events = read_wal_events(wal_path).ok()?;
    if events.is_empty() || events.last().and_then(WalEvent::id).is_none() {
        return None;
    }
    let by_id: BTreeMap<u64, &WalEvent> = events
        .iter()
        .filter_map(|ev| ev.id().map(|id| (id, ev)))
        .collect();
    resolve_resumable_leaf_in_map(&by_id, target)
}

fn resolve_resumable_leaf_in_map(by_id: &BTreeMap<u64, &WalEvent>, target: u64) -> Option<u64> {
    let mut cur = Some(target);
    let mut visited: HashSet<u64> = HashSet::new();
    while let Some(id) = cur {
        if !visited.insert(id) {
            return None;
        }
        let ev = by_id.get(&id).copied()?;
        match ev {
            WalEvent::SessionInit { .. } | WalEvent::Checkpoint { .. } => return None,
            WalEvent::BranchBase { .. }
            | WalEvent::RuntimeUpdate { .. }
            | WalEvent::Fold { .. } => return Some(id),
            WalEvent::Message {
                role,
                text,
                tool_calls,
                ..
            } => match role {
                WalRole::System | WalRole::User => return Some(id),
                WalRole::Assistant => {
                    let has_text = text.as_deref().is_some_and(|t| !t.is_empty());
                    if !tool_calls.is_empty() || !has_text {
                        cur = ev.parent_id();
                        continue;
                    }
                    return Some(id);
                }
                WalRole::Tool => {
                    let mut seen_call_ids: Vec<&str> = Vec::new();
                    let mut scan = Some(id);
                    let mut scan_visited: HashSet<u64> = HashSet::new();
                    let mut anc: Option<(u64, &WalEvent)> = None;
                    while let Some(sid) = scan {
                        if !scan_visited.insert(sid) {
                            return None;
                        }
                        let sev = by_id.get(&sid).copied()?;
                        if let WalEvent::Message {
                            role: WalRole::Tool,
                            tool_call_id,
                            ..
                        } = sev
                        {
                            seen_call_ids.push(tool_call_id.as_deref().unwrap_or(""));
                            scan = sev.parent_id();
                        } else {
                            anc = Some((sid, sev));
                            break;
                        }
                    }

                    if let Some((_anc_id, anc_ev)) = anc
                        && let WalEvent::Message {
                            role: WalRole::Assistant,
                            tool_calls,
                            ..
                        } = anc_ev
                        && !tool_calls.is_empty()
                    {
                        let expected: HashSet<&str> =
                            tool_calls.iter().map(|tc| tc.id.as_str()).collect();
                        let mut matched: HashSet<&str> = HashSet::with_capacity(expected.len());
                        let mut has_orphan = false;
                        for cid in seen_call_ids {
                            if expected.contains(cid) {
                                matched.insert(cid);
                            } else {
                                has_orphan = true;
                                break;
                            }
                        }
                        if !has_orphan && matched.len() == expected.len() {
                            return Some(id);
                        }
                        cur = anc_ev.parent_id();
                        continue;
                    }
                    cur = anc.map(|(aid, _)| aid);
                    continue;
                }
            },
        }
    }
    None
}

fn read_wal_events(path: &Path) -> io::Result<Vec<WalEvent>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<WalEvent>(&line) {
            events.push(ev);
        }
    }
    Ok(events)
}

fn short_ts(ts: &str) -> String {
    if let Some((_, time_part)) = ts.split_once('T') {
        time_part.chars().take(8).collect()
    } else {
        ts.chars().take(8).collect()
    }
}

/// Parse `<input ...>...</input>` Maildir envelope wrappers into individual `(origin, clean_text)`
/// entries so multi-message batches preserve per-message provenance and model-framed wrappers
/// normalize back to their original display text.
pub fn unwrap_maildir_inputs_with_origin(
    raw: &str,
) -> Vec<(Option<workbench_proto::PromptOrigin>, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.starts_with("<input ") || !trimmed.ends_with("</input>") {
        let pre_stripped = workbench_proto::strip_anix_ui_spec_prefix(trimmed);
        if let Some((framed_origin, clean)) = workbench_proto::extract_framed_prompt(&pre_stripped) {
            return vec![(
                Some(framed_origin),
                workbench_proto::strip_anix_ui_spec_prefix(&clean),
            )];
        }
        return vec![(None, pre_stripped)];
    }
    let mut parts = Vec::new();
    let mut rest = trimmed;
    while let Some(start) = rest.find("<input ") {
        let after_start = &rest[start..];
        let Some(gt) = after_start.find('>') else {
            break;
        };
        let attrs = &after_start["<input ".len()..gt];
        let attr_origin = extract_xml_attr(attrs, "from")
            .and_then(workbench_proto::PromptOrigin::from_maildir_from);
        let body_and_tail = &after_start[gt + 1..];
        let Some(close) = body_and_tail.find("</input>") else {
            break;
        };
        let inner = body_and_tail[..close].trim();
        if !inner.is_empty() {
            let pre_stripped = workbench_proto::strip_anix_ui_spec_prefix(inner);
            if let Some((framed_origin, clean)) = workbench_proto::extract_framed_prompt(&pre_stripped)
            {
                parts.push((
                    attr_origin.or(Some(framed_origin)),
                    workbench_proto::strip_anix_ui_spec_prefix(&clean),
                ));
            } else {
                parts.push((attr_origin, pre_stripped));
            }
        }
        rest = &body_and_tail[close + "</input>".len()..];
    }
    if parts.is_empty() {
        vec![(None, trimmed.to_owned())]
    } else {
        parts
    }
}

fn extract_xml_attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let start = attrs.find(&needle)? + needle.len();
    let rest = &attrs[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Strip `<input ...>...</input>` Maildir envelope wrappers so UI views (`/rewind`, `/tree`,
/// `/resume` replay) display clean user prompt text.
pub fn unwrap_maildir_input(raw: &str) -> String {
    let parts = unwrap_maildir_inputs_with_origin(raw);
    if parts.is_empty() {
        raw.trim().to_owned()
    } else {
        parts
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

fn truncate_one_line(raw: &str, max_chars: usize) -> String {
    workbench_proto::truncate_single_line(raw, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anix_proto::IR_VERSION;
    use anix_proto::wal::WalConfigSnapshot;

    #[test]
    fn builds_branching_tree_graph_and_active_lineage() {
        let tmp =
            std::env::temp_dir().join(format!("anix-agent-walview-{}.jsonl", uuid::Uuid::new_v4()));
        let lines = [
            serde_json::to_string(&WalEvent::SessionInit {
                id: Some(1),
                ir_version: IR_VERSION,
                ts: "2026-11-27T02:00:00Z".into(),
                session_id: Some("sid-1".into()),
                config: WalConfigSnapshot::default(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(2),
                parent_id: Some(1),
                turn_id: 0,
                role: WalRole::System,
                ts: "2026-11-27T02:00:00Z".into(),
                text: Some("sys".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(3),
                parent_id: Some(2),
                turn_id: 1,
                role: WalRole::User,
                ts: "2026-11-27T02:00:01Z".into(),
                text: Some("first".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(4),
                parent_id: Some(3),
                turn_id: 2,
                role: WalRole::Assistant,
                ts: "2026-11-27T02:00:02Z".into(),
                text: Some("branch A".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(5),
                parent_id: Some(3),
                turn_id: 3,
                role: WalRole::Assistant,
                ts: "2026-11-27T02:00:03Z".into(),
                text: Some("branch B".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: Some(TokenUsage {
                    input_tokens: 12_000,
                    output_tokens: 450,
                    cached_tokens: Some(8_000),
                    cache_write_tokens: None,
                    reasoning_tokens: Some(120),
                    cost: None,
                }),
                message_ids: Vec::new(),
            })
            .unwrap(),
        ];
        fs::write(&tmp, format!("{}\n", lines.join("\n"))).unwrap();

        let graph = WalGraph::load(&tmp, None).unwrap();
        assert_eq!(graph.head_id, Some(5));
        assert_eq!(graph.rows.len(), 5);
        assert!(graph.find_node(5).unwrap().is_head);
        assert!(graph.find_node(3).unwrap().on_active_lineage);
        assert!(!graph.find_node(4).unwrap().on_active_lineage);

        let (usage, ctx_tok) = load_wal_usage_summary(&tmp, None);
        assert_eq!(usage.input_tokens, 12_000);
        assert_eq!(usage.output_tokens, 450);
        assert_eq!(ctx_tok, Some(12_450));

        let replay = load_recent_replay(&tmp, None, 10);
        assert_eq!(replay.len(), 2);
        assert_eq!(
            replay[0],
            ReplayEntry::User {
                text: "first".into(),
                origin: None,
            }
        );
        assert_eq!(
            replay[1],
            ReplayEntry::Assistant {
                text: "branch B".into(),
                input_tokens: Some(12_000),
                output_tokens: Some(450),
            }
        );

        let (rc, body) = parse_anchored_tool_output("[t5] exit=0\nhello\nworld", false);
        assert_eq!(rc, 0);
        assert_eq!(body, "hello\nworld");

        let rps = graph.rewind_points();
        assert_eq!(rps.len(), 1);
        assert_eq!(rps[0].user_node_id, 3);
        assert_eq!(rps[0].before_leaf, Some(2));
        assert_eq!(rps[0].after_leaf, 5);
        assert_eq!(
            unwrap_maildir_input("<input source=\"a.msg\" from=\"user\">\nhello world\n</input>"),
            "hello world"
        );
        let agent_origin = workbench_proto::PromptOrigin::Agent {
            node_id: Some("worker-1".into()),
            session_id: Some("s-caller".into()),
            hop: 1,
            intent: None,
            message_id: None,
            in_reply_to: None,
        };
        let batch = format!(
            "<input source=\"1.msg\" from=\"user\">\nhuman msg\n</input>\n\n<input source=\"2.msg\" from=\"{}\">\n{}\n</input>",
            agent_origin.to_maildir_from(),
            workbench_proto::format_model_prompt(&agent_origin, "agent msg"),
        );
        let parsed_batch = unwrap_maildir_inputs_with_origin(&batch);
        assert_eq!(parsed_batch.len(), 2);
        assert_eq!(
            parsed_batch[0],
            (
                Some(workbench_proto::PromptOrigin::Human),
                "human msg".into()
            )
        );
        assert_eq!(parsed_batch[1], (Some(agent_origin), "agent msg".into()));

        let exported = export_wal_to_markdown(
            &tmp,
            None,
            ExportMetadata {
                session_id: "s-demo",
                title: "Branch Demo",
                cwd: "/tmp/demo",
                model: "test-model",
                exported_at: "2026-11-27T12:00:00Z",
            },
        )
        .expect("should export active lineage");
        assert!(exported.contains("# Branch Demo"));
        assert!(exported.contains("12000 in / 450 out"));
        assert!(exported.contains("## User"));
        assert!(exported.contains("first"));
        assert!(exported.contains("## Assistant"));
        assert!(exported.contains("branch B"));
        assert!(!exported.contains("branch A"));

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn resolve_resumable_leaf_heals_unclosed_and_partial_tool_call_leaves() {
        use anix_proto::ir::ToolCall;
        use serde_json::json;

        let tmp = std::env::temp_dir().join(format!(
            "anix-agent-safe-leaf-{}.wal.jsonl",
            std::process::id()
        ));
        let mk_call = |id: &str| ToolCall {
            id: id.into(),
            name: "shell".into(),
            arguments: json!({"cmd": "sleep 10"}),
        };
        let lines = [
            serde_json::to_string(&WalEvent::SessionInit {
                id: Some(1),
                ir_version: 1,
                session_id: Some("s-leaf".into()),
                ts: "2026-11-30T04:00:00Z".into(),
                config: WalConfigSnapshot::default(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(2),
                parent_id: Some(1),
                turn_id: 0,
                role: WalRole::System,
                ts: "2026-11-30T04:00:00Z".into(),
                text: Some("sys".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(3),
                parent_id: Some(2),
                turn_id: 1,
                role: WalRole::User,
                ts: "2026-11-30T04:00:01Z".into(),
                text: Some("clone repos".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            // Node #4: unclosed single tool_call assistant (interrupted via Esc/SIGINT)
            serde_json::to_string(&WalEvent::Message {
                id: Some(4),
                parent_id: Some(3),
                turn_id: 2,
                role: WalRole::Assistant,
                ts: "2026-11-30T04:00:02Z".into(),
                text: None,
                reasoning: Some("thinking".into()),
                tool_calls: vec![mk_call("tc_single")],
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            // Parallel branch off #3: #5 calls tc_a + tc_b, #6 answers tc_a (partial!), #7 answers tc_b (closed!)
            serde_json::to_string(&WalEvent::Message {
                id: Some(5),
                parent_id: Some(3),
                turn_id: 3,
                role: WalRole::Assistant,
                ts: "2026-11-30T04:00:03Z".into(),
                text: None,
                reasoning: None,
                tool_calls: vec![mk_call("tc_a"), mk_call("tc_b")],
                tool_call_id: None,
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(6),
                parent_id: Some(5),
                turn_id: 4,
                role: WalRole::Tool,
                ts: "2026-11-30T04:00:04Z".into(),
                text: Some("[t4] exit=0\nok".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: Some("tc_a".into()),
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&WalEvent::Message {
                id: Some(7),
                parent_id: Some(6),
                turn_id: 5,
                role: WalRole::Tool,
                ts: "2026-11-30T04:00:05Z".into(),
                text: Some("[t5] exit=0\nok".into()),
                reasoning: None,
                tool_calls: Vec::new(),
                tool_call_id: Some("tc_b".into()),
                is_error: false,
                media: Vec::new(),
                provider_opaque: None,
                usage: None,
                message_ids: Vec::new(),
            })
            .unwrap(),
        ];
        fs::write(&tmp, format!("{}\n", lines.join("\n"))).unwrap();

        assert_eq!(resolve_resumable_leaf(&tmp, None), None);
        assert_eq!(resolve_resumable_leaf(&tmp, Some(1)), None);
        assert_eq!(resolve_resumable_leaf(&tmp, Some(999)), None);
        assert_eq!(resolve_resumable_leaf(&tmp, Some(3)), Some(3));
        // Unclosed assistant (#4) heals back to #3.
        assert_eq!(resolve_resumable_leaf(&tmp, Some(4)), Some(3));
        // Partial parallel tool (#6) heals past #5 back to #3.
        assert_eq!(resolve_resumable_leaf(&tmp, Some(6)), Some(3));
        // Fully closed parallel tool (#7) stays #7.
        assert_eq!(resolve_resumable_leaf(&tmp, Some(7)), Some(7));

        let graph = WalGraph::load(&tmp, Some(7)).unwrap();
        assert!(!graph.find_node(4).unwrap().selectable_leaf);
        assert!(!graph.find_node(5).unwrap().selectable_leaf);
        assert!(!graph.find_node(6).unwrap().selectable_leaf);
        assert!(graph.find_node(7).unwrap().selectable_leaf);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn unwrap_maildir_strips_anix_ctx_before_workflow_framing() {
        let framed = workbench_proto::format_model_prompt(
            &workbench_proto::PromptOrigin::Workflow {
                run_id: "bot:materials-curator".into(),
                step: "ev_1234".into(),
            },
            "[Bot Request Response]\nAnswer: 合并归档",
        );
        let with_ctx = format!(
            "<anix-ctx id=\"bot:materials-curator\" v=\"abc\">\nYou are bot.\n</anix-ctx>\n\n{framed}"
        );
        let wrapped = format!(
            "<input from=\"workflow:bot:materials-curator/ev_1234\">\n{with_ctx}\n</input>"
        );
        let parts = unwrap_maildir_inputs_with_origin(&wrapped);
        assert_eq!(parts.len(), 1);
        assert_eq!(
            parts[0].0,
            Some(workbench_proto::PromptOrigin::Workflow {
                run_id: "bot:materials-curator".into(),
                step: "ev_1234".into(),
            })
        );
        assert_eq!(parts[0].1, "[Bot Request Response]\nAnswer: 合并归档");
        assert!(!parts[0].1.contains("[Anix Workflow Message]"));
    }
}
