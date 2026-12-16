//! Unified persisted-session hydration shared by daemon startup (`WorkbenchEngine::start`) and
//! lazy cold-load (`WorkbenchEngine::open_or_get_session_with_options`) so startup never diverges
//! from cold-load on `approval_policy`, WAL leaf recovery, or ACP telemetry/defaults.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anix_proto::trace::ContextWatermark;
use workbench_core::models::ModelsCacheFile;
use workbench_core::session::{SessionMeta, inspect_acp_session_telemetry, save_session_meta};
use workbench_core::wal_view::{load_recent_replay, resolve_resumable_leaf};
use workbench_core::workbench::SessionRuntime;
use workbench_core::worktree::{detect_git_status, synthesize_untracked_diff};
use workbench_proto::{ApprovalPolicy, DiffFileDto, DiffResponse, SessionListItem};

/// Hydrate a persisted session from disk into a [`SessionRuntime`] without holding the engine lock.
///
/// Guarantees:
/// - Always preserves `meta.approval_policy` (aligned with `meta.acp_mode` when present) unless an
///   explicit startup CLI `policy_override` is provided.
/// - Validates & heals dangling WAL `active_leaf` pointers before WAL replay.
/// - Hydrates ACP telemetry, backfills missing `model`/`reasoning_effort`/`last_context_*`, and
///   never bleeds native `anix` defaults into ACP sessions.
pub(super) fn hydrate_persisted_session_runtime(
    dir: PathBuf,
    mut meta: SessionMeta,
    policy_override: Option<ApprovalPolicy>,
    always_allowed: HashSet<String>,
    home_dir: &Path,
    native_defaults: Option<(String, String, u32)>,
) -> SessionRuntime {
    let mut dirty = false;

    let safe_leaf = resolve_resumable_leaf(&meta.active_wal, meta.active_leaf);
    if safe_leaf != meta.active_leaf {
        meta.active_leaf = safe_leaf;
        dirty = true;
    }

    let policy = if let Some(override_policy) = policy_override {
        if meta.approval_policy != override_policy {
            meta.approval_policy = override_policy;
            dirty = true;
        }
        override_policy
    } else if let Some(ref raw_mode) = meta.acp_mode {
        let aligned = workbench_proto::policy_for_acp_mode(raw_mode);
        if meta.approval_policy != aligned {
            meta.approval_policy = aligned;
            dirty = true;
        }
        aligned
    } else {
        meta.approval_policy
    };

    let acp_replay_pending = meta.acp_profile.is_some() && meta.acp_session_id.is_some();
    let acp_telemetry = meta.acp_profile.as_deref().map(|prof| {
        inspect_acp_session_telemetry(home_dir, Some(&dir), prof, meta.acp_session_id.as_deref())
    });
    if let Some(ref tel) = acp_telemetry {
        if meta.model.is_none()
            && let Some(ref m) = tel.model
        {
            meta.model = Some(m.clone());
            dirty = true;
        }
        if meta.reasoning_effort.is_none()
            && let Some(ref eff) = tel.effort
        {
            meta.reasoning_effort = Some(eff.clone());
            dirty = true;
        }
        if meta.last_context_tokens.is_none()
            && let Some(c) = tel.context
        {
            meta.last_context_tokens = Some(c.tokens);
            meta.last_context_max_tokens = Some(c.max_tokens);
            dirty = true;
        }
    }
    if dirty {
        let _ = save_session_meta(&dir, &meta);
    }

    let (draft_model, draft_provider, draft_max_tokens) = if let Some(ref prof) = meta.acp_profile {
        let m = meta.model.clone().unwrap_or_else(|| prof.clone());
        let p = format!("acp:{prof}");
        let max_t = acp_telemetry
            .as_ref()
            .and_then(|t| t.context.map(|c| c.max_tokens))
            .or(meta.last_context_max_tokens)
            .unwrap_or(0);
        (m, p, max_t)
    } else {
        native_defaults.unwrap_or_else(|| ("default".into(), "-".into(), 0))
    };

    let mut sess = SessionRuntime::new(
        dir,
        meta,
        true,
        draft_model,
        draft_provider,
        draft_max_tokens,
        policy,
        always_allowed,
        acp_replay_pending,
    );
    if let Some(ref tel) = acp_telemetry {
        let fallback_ctx = sess
            .meta
            .last_context_tokens
            .zip(sess.meta.last_context_max_tokens)
            .filter(|(_, max)| *max > 0)
            .map(|(tokens, max_tokens)| ContextWatermark { tokens, max_tokens });
        sess.seed_acp_telemetry(tel.usage, tel.turn_count, tel.context.or(fallback_ctx));
    }
    if sess.meta.acp_profile.is_none() {
        let replay = load_recent_replay(&sess.meta.active_wal, sess.meta.active_leaf, 40);
        if !replay.is_empty() {
            sess.timeline.seed_from_wal_replay("main", &replay);
        }
    }
    sess
}

pub(super) fn is_cold_subagent_item(item: &SessionListItem, cutoff_unix: u64) -> bool {
    let is_subagent = item.parent_session_id.is_some() || item.delegated_by.is_some();
    if !is_subagent {
        return false;
    }
    if item.is_open
        || item.is_busy
        || item.has_unread
        || item.has_pending_approval
        || item.has_pending_elicitation
    {
        return false;
    }
    match workbench_core::models::parse_rfc3339_unix(&item.updated_at)
        .and_then(|t| u64::try_from(t).ok())
    {
        Some(ts) => ts < cutoff_unix,
        None => false,
    }
}

pub(super) fn seed_acp_capabilities_from_cache(sess: &mut SessionRuntime, cache: &ModelsCacheFile) {
    if let Some(prof) = sess.meta.acp_profile.as_deref()
        && let Some(entry) = cache.acp_profile(prof)
    {
        sess.capabilities.apply_cached_acp_models(
            &entry.available_models,
            &entry.model_options,
            &entry.available_thought_levels,
        );
    }
}

pub(super) fn collect_git_diff(cwd: &Path) -> DiffResponse {
    let (branch, _) = detect_git_status(cwd);
    let Some(branch_name) = branch else {
        return DiffResponse {
            cwd: cwd.display().to_string(),
            branch: None,
            is_git_repo: false,
            files: Vec::new(),
            raw_diff: String::new(),
        };
    };

    let status_out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();

    let raw_diff = Command::new("git")
        .args(["diff", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();

    let mut diff_by_path: BTreeMap<String, String> = BTreeMap::new();
    let mut cur_path: Option<String> = None;
    let mut cur_buf = String::new();
    for line in raw_diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(prev) = cur_path.take() {
                diff_by_path.insert(prev, std::mem::take(&mut cur_buf));
            }
            let path = rest.split(" b/").nth(1).unwrap_or(rest).trim().to_owned();
            cur_path = Some(path);
        }
        cur_buf.push_str(line);
        cur_buf.push('\n');
    }
    if let Some(prev) = cur_path {
        diff_by_path.insert(prev, cur_buf);
    }

    let mut files = Vec::new();
    for line in status_out.lines() {
        if line.len() < 4 || !line.is_char_boundary(2) || !line.is_char_boundary(3) {
            continue;
        }
        let code = line[..2].trim().to_owned();
        let path = line[3..].trim().trim_matches('"').to_owned();
        let file_diff = if let Some(d) = diff_by_path.remove(&path) {
            d
        } else if code == "??" {
            synthesize_untracked_diff(&cwd.join(&path), &path, 200)
        } else {
            String::new()
        };

        let mut additions = 0usize;
        let mut deletions = 0usize;
        for l in file_diff.lines() {
            if l.starts_with('+') && !l.starts_with("+++") {
                additions += 1;
            } else if l.starts_with('-') && !l.starts_with("---") {
                deletions += 1;
            }
        }

        files.push(DiffFileDto {
            path,
            status: if code.is_empty() { "M".into() } else { code },
            additions,
            deletions,
            diff: file_diff,
        });
    }

    DiffResponse {
        cwd: cwd.display().to_string(),
        branch: Some(branch_name),
        is_git_repo: true,
        files,
        raw_diff,
    }
}

pub(super) fn fuzzy_file_score(path: &str, query_lower: &str) -> Option<i32> {
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    if basename == query_lower {
        return Some(1000);
    }
    if basename.starts_with(query_lower) {
        return Some(800);
    }
    if let Some(pos) = basename.find(query_lower) {
        return Some(600 - pos as i32);
    }
    if let Some(pos) = lower.find(query_lower) {
        return Some(400 - pos as i32);
    }
    let mut qi = query_lower.chars().peekable();
    let mut matched = 0i32;
    for ch in lower.chars() {
        if qi.peek() == Some(&ch) {
            qi.next();
            matched += 1;
        }
    }
    if qi.peek().is_none() {
        Some(100 + matched)
    } else {
        None
    }
}
