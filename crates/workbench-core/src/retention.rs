//! Zero-maintenance background retention & safe cleanup for managed worktrees,
//! regenerable build caches, debug logs (`acp-bridge.jsonl`), and expired delegated subagents.
//!
//! Safety guarantees (modeled after Claude Code's `cleanupPeriodDays` + strict no-git fallback):
//! 1. **Root user conversations are NEVER deleted automatically.**
//! 2. **User-created worktrees are NEVER touched** — only `~/.local/share/anix/worktrees/sub-*`.
//! 3. **Dirty or unmerged Git worktrees NEVER lose source files or commits** — only git-ignored,
//!    marker-verified regenerable build caches (`target/`, `node_modules/`, `.venv/`, etc.) are pruned.
//! 4. **Works 100% safely when `git` is not installed or workspaces are non-Git CoW copies**:
//!    never assumes a non-Git copy is clean on a short timer; prunes only marker-verified build caches
//!    after `worktree_cleanup_hours`, and only removes the full CoW copy after `retention_days` (> 0).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use crate::models::{now_unix_secs, parse_rfc3339_unix};
use crate::session::{SessionMeta, normalize_cwd_path};

/// Default minimum interval between periodic automatic sweeps (6 hours).
pub const DEFAULT_SWEEP_INTERVAL_SECS: u64 = 6 * 3600;
/// Default age (days) before removing pure diagnostic `acp-bridge.jsonl` and stale inbox `.msg` files.
pub const DEFAULT_DEBUG_LOG_DAYS: u32 = 7;

/// Parameters controlling a single retention sweep.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    pub sessions_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub media_dir: PathBuf,
    pub stamp_path: PathBuf,
    /// Days to retain expired delegated subagent sessions, non-Git CoW copies, and temp media (`0` = keep forever).
    pub retention_days: u32,
    /// Hours of inactivity before cleaning clean Git worktrees and regenerable build caches.
    pub worktree_cleanup_hours: u32,
    /// Days of inactivity before removing diagnostic `acp-bridge.jsonl` and stale inbox files.
    pub debug_log_days: u32,
    /// Session IDs currently open/live in daemon memory (strictly skipped).
    pub active_session_ids: HashSet<String>,
    /// Normalized worktree directories referenced by currently open/live sessions (strictly skipped).
    pub active_worktree_dirs: HashSet<PathBuf>,
}

/// Summary metrics emitted by [`run_retention_sweep`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RetentionReport {
    pub worktrees_removed: usize,
    pub build_caches_pruned: usize,
    pub debug_logs_removed: usize,
    pub subagent_sessions_pruned: usize,
    pub media_files_removed: usize,
    pub bytes_reclaimed: u64,
}

impl RetentionReport {
    pub fn any_change(&self) -> bool {
        self.worktrees_removed > 0
            || self.build_caches_pruned > 0
            || self.debug_logs_removed > 0
            || self.subagent_sessions_pruned > 0
            || self.media_files_removed > 0
    }
}

/// Return `true` when `.last-cleanup` is absent or older than `interval_secs`.
pub fn should_run_sweep(stamp_path: &Path, interval_secs: u64, now_unix: u64) -> bool {
    let Ok(raw) = fs::read_to_string(stamp_path) else {
        return true;
    };
    let Ok(last) = raw.trim().parse::<u64>() else {
        return true;
    };
    now_unix.saturating_sub(last) >= interval_secs
}

fn write_sweep_stamp(stamp_path: &Path, now_unix: u64) {
    if let Some(parent) = stamp_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(stamp_path, format!("{now_unix}\n"));
}

fn now_unix_u64() -> u64 {
    now_unix_secs().max(0) as u64
}

fn parse_rfc3339_u64(s: &str) -> Option<u64> {
    parse_rfc3339_unix(s).and_then(|v| u64::try_from(v).ok())
}

/// Execute one complete, panic-free retention sweep.
pub fn run_retention_sweep(cfg: &RetentionConfig) -> RetentionReport {
    run_retention_sweep_at(cfg, now_unix_u64())
}

/// Deterministic timestamp variant of [`run_retention_sweep`] for unit testing.
pub fn run_retention_sweep_at(cfg: &RetentionConfig, now_unix: u64) -> RetentionReport {
    let mut report = RetentionReport::default();

    // Index last activity timestamp per managed worktree from session metadata so a recently-used
    // worktree whose root directory mtime wasn't bumped is still respected.
    let wt_last_used = sweep_sessions(cfg, now_unix, &mut report);
    sweep_managed_worktrees(cfg, now_unix, &wt_last_used, &mut report);
    sweep_media(cfg, now_unix, &mut report);
    write_sweep_stamp(&cfg.stamp_path, now_unix);
    report
}

fn is_managed_worktree_path(cwd: &Path) -> bool {
    crate::worktree::is_managed_worktree_path(cwd)
}

fn file_mtime_unix(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn dir_size_bounded(root: &Path, max_entries: usize) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            seen += 1;
            if seen > max_entries {
                return total;
            }
            let Ok(md) = entry.metadata() else {
                continue;
            };
            if md.is_symlink() {
                continue;
            }
            if md.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(md.len());
            }
        }
    }
    total
}

fn sweep_sessions(
    cfg: &RetentionConfig,
    now_unix: u64,
    report: &mut RetentionReport,
) -> HashMap<PathBuf, u64> {
    let mut wt_last_used: HashMap<PathBuf, u64> = HashMap::new();
    let debug_cutoff = now_unix.saturating_sub(u64::from(cfg.debug_log_days) * 86_400);
    let subagent_cutoff = (cfg.retention_days > 0)
        .then(|| now_unix.saturating_sub(u64::from(cfg.retention_days) * 86_400));

    let Ok(project_dirs) = fs::read_dir(&cfg.sessions_dir) else {
        return wt_last_used;
    };
    for proj_entry in project_dirs.flatten() {
        let proj_path = proj_entry.path();
        if !proj_path.is_dir() {
            continue;
        }
        let Ok(sess_dirs) = fs::read_dir(&proj_path) else {
            continue;
        };
        for sess_entry in sess_dirs.flatten() {
            let sess_dir = sess_entry.path();
            if !sess_dir.is_dir() {
                continue;
            }
            let meta_path = sess_dir.join("meta.json");
            let meta_opt: Option<SessionMeta> = fs::read_to_string(&meta_path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok());

            let Some(meta) = meta_opt else {
                continue;
            };

            let updated_unix = parse_rfc3339_u64(&meta.updated_at)
                .or_else(|| file_mtime_unix(&meta_path))
                .unwrap_or(now_unix);

            let norm_cwd = normalize_cwd_path(&meta.cwd);
            if is_managed_worktree_path(&norm_cwd) {
                wt_last_used
                    .entry(norm_cwd.clone())
                    .and_modify(|ts| *ts = (*ts).max(updated_unix))
                    .or_insert(updated_unix);
            }

            if cfg.active_session_ids.contains(&meta.id) {
                continue;
            }

            // Only explicitly delegated sessions are eligible for cold subagent auto-pruning;
            // detached root sessions (whose `parent_session_id`/`delegated_by` were cleared) are
            // preserved even if their cwd still points at a managed worktree directory.
            let is_delegated_subagent =
                meta.parent_session_id.is_some() || meta.delegated_by.is_some();

            // 1. Prune expired delegated subagent session directories (NEVER root user sessions!).
            if is_delegated_subagent
                && let Some(cutoff) = subagent_cutoff
                && updated_unix < cutoff
            {
                let bytes = dir_size_bounded(&sess_dir, 2_000);
                if fs::remove_dir_all(&sess_dir).is_ok() {
                    report.subagent_sessions_pruned += 1;
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
                    continue;
                }
            }

            // 2. Clean pure diagnostic `acp-bridge.jsonl` and stale inbox messages on cold sessions.
            if updated_unix < debug_cutoff {
                let bridge_log = sess_dir.join("acp-bridge.jsonl");
                if let Ok(md) = fs::metadata(&bridge_log)
                    && fs::remove_file(&bridge_log).is_ok()
                {
                    report.debug_logs_removed += 1;
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(md.len());
                }
                for sub in ["inbox/cur", "inbox/tmp"] {
                    let dir = sess_dir.join(sub);
                    if let Ok(rd) = fs::read_dir(&dir) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            if p.is_file()
                                && file_mtime_unix(&p).is_some_and(|t| t < debug_cutoff)
                                && let Ok(md) = fs::metadata(&p)
                                && fs::remove_file(&p).is_ok()
                            {
                                report.bytes_reclaimed =
                                    report.bytes_reclaimed.saturating_add(md.len());
                            }
                        }
                    }
                }
            }
        }
    }
    wt_last_used
}

fn sweep_media(cfg: &RetentionConfig, now_unix: u64, report: &mut RetentionReport) {
    if cfg.retention_days == 0 {
        return;
    }
    let cutoff = now_unix.saturating_sub(u64::from(cfg.retention_days) * 86_400);
    let Ok(rd) = fs::read_dir(&cfg.media_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if file_mtime_unix(&path).is_some_and(|t| t < cutoff)
            && let Ok(md) = fs::metadata(&path)
            && fs::remove_file(&path).is_ok()
        {
            report.media_files_removed += 1;
            report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(md.len());
        }
    }
}

fn sweep_managed_worktrees(
    cfg: &RetentionConfig,
    now_unix: u64,
    wt_last_used: &HashMap<PathBuf, u64>,
    report: &mut RetentionReport,
) {
    let Ok(rd) = fs::read_dir(&cfg.worktrees_dir) else {
        return;
    };
    let wt_cutoff = now_unix.saturating_sub(u64::from(cfg.worktree_cleanup_hours) * 3600);
    let cow_cutoff = (cfg.retention_days > 0)
        .then(|| now_unix.saturating_sub(u64::from(cfg.retention_days) * 86_400));

    let mut repos_to_prune: HashSet<PathBuf> = HashSet::new();

    for entry in rd.flatten() {
        let wt_dir = entry.path();
        if !wt_dir.is_dir() {
            continue;
        }
        let Some(name) = wt_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Safety rail: strictly manage `sub-*` worktrees only.
        if !name.starts_with("sub-") {
            continue;
        }

        let norm_wt = normalize_cwd_path(&wt_dir);
        if cfg.active_worktree_dirs.contains(&norm_wt) {
            continue;
        }

        let dir_mtime = file_mtime_unix(&wt_dir).unwrap_or(0);
        let git_mtime = file_mtime_unix(&wt_dir.join(".git")).unwrap_or(0);
        let sess_mtime = wt_last_used.get(&norm_wt).copied().unwrap_or(0);
        let last_activity = dir_mtime.max(git_mtime).max(sess_mtime);
        if last_activity >= wt_cutoff {
            continue;
        }

        // Check if this is a Git worktree (`.git` file pointing to parent repo) and whether `git`
        // is actually installed and functional on this machine.
        let git_dot = wt_dir.join(".git");
        let is_git_worktree = git_dot.exists();
        if is_git_worktree {
            let Some(status) = inspect_git_worktree(&wt_dir) else {
                // Fail-closed: `.git` is present, so NEVER fall through to CoW directory deletion
                // when `git` is unavailable or returns an error — preserve uncommitted user work.
                prune_regenerable_caches(&wt_dir, false, report);
                continue;
            };
            if status.clean && status.unique_commits == 0 {
                let bytes = dir_size_bounded(&wt_dir, 50_000);
                if remove_git_worktree(
                    &wt_dir,
                    status.repo_root.as_deref(),
                    status.branch.as_deref(),
                ) {
                    if let Some(rr) = status.repo_root {
                        repos_to_prune.insert(rr);
                    }
                    report.worktrees_removed += 1;
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
                    continue;
                }
            }
            // Dirty or unmerged commits: NEVER delete source code! Only prune git-ignored
            // regenerable build/dependency caches (`target/`, `node_modules/`, etc.).
            prune_regenerable_caches(&wt_dir, true, report);
            continue;
        }

        // Non-Git CoW copy OR machine without `git` installed OR deleted parent repository:
        // 1. If idle >= `retention_days` (when enabled), clean the expired managed copy.
        if let Some(cutoff) = cow_cutoff
            && last_activity < cutoff
        {
            let bytes = dir_size_bounded(&wt_dir, 50_000);
            if fs::remove_dir_all(&wt_dir).is_ok() {
                report.worktrees_removed += 1;
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
                continue;
            }
        }
        // 2. Otherwise preserve all user/agent files and ONLY prune marker-verified build caches.
        prune_regenerable_caches(&wt_dir, false, report);
    }

    for repo in repos_to_prune {
        let _ = Command::new("git")
            .current_dir(&repo)
            .args(["worktree", "prune"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct GitWorktreeInspection {
    clean: bool,
    unique_commits: usize,
    repo_root: Option<PathBuf>,
    branch: Option<String>,
}

/// Inspect a Git worktree safely. Returns `None` if `git` is not installed or the repo is broken.
fn inspect_git_worktree(wt_dir: &Path) -> Option<GitWorktreeInspection> {
    let status_out = Command::new("git")
        .current_dir(wt_dir)
        .args(["status", "--porcelain"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }
    let clean = String::from_utf8_lossy(&status_out.stdout)
        .lines()
        .all(|l| l.trim().is_empty());

    let branch = Command::new("git")
        .current_dir(wt_dir)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty());

    // Count commits reachable from HEAD that are NOT reachable from any other branch or remote.
    let mut rev_cmd = Command::new("git");
    rev_cmd
        .current_dir(wt_dir)
        .args(["rev-list", "--count", "HEAD", "--not"]);
    if let Some(ref br) = branch {
        rev_cmd.arg(format!("--exclude=refs/heads/{br}"));
    }
    rev_cmd
        .args(["--branches", "--remotes"])
        .stdin(Stdio::null());
    let rev_out = rev_cmd.output().ok()?;
    if !rev_out.status.success() {
        return None;
    }
    let unique_commits = String::from_utf8_lossy(&rev_out.stdout)
        .trim()
        .parse::<usize>()
        .ok()?;

    let repo_root = Command::new("git")
        .current_dir(wt_dir)
        .args(["rev-parse", "--git-common-dir"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let p = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
            let abs = if p.is_absolute() { p } else { wt_dir.join(p) };
            abs.parent().map(Path::to_path_buf)
        })
        .filter(|p| p.is_dir());

    Some(GitWorktreeInspection {
        clean,
        unique_commits,
        repo_root,
        branch,
    })
}

fn remove_git_worktree(wt_dir: &Path, repo_root: Option<&Path>, branch: Option<&str>) -> bool {
    let removed = if let Some(rr) = repo_root {
        Command::new("git")
            .current_dir(rr)
            .args([
                "worktree",
                "remove",
                "--force",
                &wt_dir.display().to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    } else {
        false
    };
    let ok = if removed || !wt_dir.exists() {
        true
    } else {
        fs::remove_dir_all(wt_dir).is_ok()
    };
    // Delete only managed `anix/sub-*` branches using safe `-d` (refuses if unmerged).
    if ok
        && let Some(rr) = repo_root
        && let Some(br) = branch
        && br.starts_with("anix/sub-")
    {
        let _ = Command::new("git")
            .current_dir(rr)
            .args(["branch", "-d", br])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    ok
}

/// Prune regenerable build/dependency caches inside a managed worktree/copy (bounded depth 3).
///
/// When `verify_git_ignore` is `true`, ALSO requires `git check-ignore -q` so tracked directories
/// are never touched. Always requires ecosystem markers (`Cargo.toml` / `CACHEDIR.TAG`,
/// `package.json`, `pyvenv.cfg`, etc.) so user folders that merely share a name are never harmed.
fn prune_regenerable_caches(root: &Path, verify_git_ignore: bool, report: &mut RetentionReport) {
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            if is_verified_build_cache_dir(&dir, &path, name) {
                if verify_git_ignore && !is_git_ignored(root, &path) {
                    continue;
                }
                let bytes = dir_size_bounded(&path, 50_000);
                if fs::remove_dir_all(&path).is_ok() {
                    report.build_caches_pruned += 1;
                    report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
                }
                continue;
            }
            if depth < 3 {
                stack.push((path, depth + 1));
            }
        }
    }
}

fn is_verified_build_cache_dir(parent: &Path, dir: &Path, name: &str) -> bool {
    match name {
        "target" => dir.join("CACHEDIR.TAG").is_file() || parent.join("Cargo.toml").is_file(),
        "node_modules" | ".next" | ".nuxt" | ".turbo" | ".parcel-cache" => {
            parent.join("package.json").is_file()
        }
        ".venv" | "venv" => dir.join("pyvenv.cfg").is_file(),
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" => true,
        _ => false,
    }
}

fn is_git_ignored(repo_dir: &Path, target: &Path) -> bool {
    let rel = target.strip_prefix(repo_dir).unwrap_or(target);
    Command::new("git")
        .current_dir(repo_dir)
        .args(["check-ignore", "-q", &rel.display().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_root(tag: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("anix-retention-{tag}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn non_git_cow_copy_prunes_verified_build_caches_but_protects_user_source() {
        let root = temp_root("nogit");
        let sessions = root.join("sessions");
        let worktrees = root.join("worktrees");
        let media = root.join("media");
        let stamp = root.join(".last-cleanup");

        // Simulated non-Git CoW copy (no `.git`, no git binary needed)
        let wt = worktrees.join("sub-deadbeef");
        fs::create_dir_all(wt.join("target/debug")).unwrap();
        fs::write(wt.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(wt.join("target/debug/huge.bin"), vec![1u8; 4096]).unwrap();
        fs::create_dir_all(wt.join("node_modules/pkg")).unwrap();
        fs::write(wt.join("package.json"), "{}").unwrap();
        fs::write(wt.join("node_modules/pkg/index.js"), "export {}").unwrap();
        // A user-authored folder named `target` WITHOUT Cargo.toml/CACHEDIR.TAG must NOT be deleted!
        fs::create_dir_all(wt.join("docs/target")).unwrap();
        fs::write(wt.join("docs/target/notes.md"), "important notes").unwrap();
        // Source file must remain intact.
        fs::write(wt.join("main.rs"), "fn main() {}").unwrap();
        // Non-managed directory must NEVER be touched.
        let user_dir = worktrees.join("manual-dir");
        fs::create_dir_all(user_dir.join("target")).unwrap();
        fs::write(user_dir.join("Cargo.toml"), "[package]\n").unwrap();

        let now = now_unix_u64() + 48 * 3600; // pretend 48h elapsed (> 24h cleanup, < 30d retention)
        let cfg = RetentionConfig {
            sessions_dir: sessions,
            worktrees_dir: worktrees.clone(),
            media_dir: media,
            stamp_path: stamp.clone(),
            retention_days: 30,
            worktree_cleanup_hours: 24,
            debug_log_days: 7,
            active_session_ids: HashSet::new(),
            active_worktree_dirs: HashSet::new(),
        };
        let rep = run_retention_sweep_at(&cfg, now);
        assert_eq!(
            rep.worktrees_removed, 0,
            "non-Git CoW copy must stay intact before retention_days"
        );
        assert_eq!(rep.build_caches_pruned, 2);
        assert!(!wt.join("target").exists());
        assert!(!wt.join("node_modules").exists());
        assert!(wt.join("main.rs").is_file());
        assert!(
            wt.join("docs/target/notes.md").is_file(),
            "unverified target dir must be preserved"
        );
        assert!(
            user_dir.join("target").is_dir(),
            "non-sub-* dir must never be touched"
        );
        assert!(!should_run_sweep(
            &stamp,
            DEFAULT_SWEEP_INTERVAL_SECS,
            now + 60
        ));
        assert!(should_run_sweep(
            &stamp,
            DEFAULT_SWEEP_INTERVAL_SECS,
            now + DEFAULT_SWEEP_INTERVAL_SECS
        ));

        // After retention_days (35 days), expired non-Git CoW copy is finally cleaned.
        let rep2 = run_retention_sweep_at(&cfg, now_unix_u64() + 35 * 86_400);
        assert_eq!(rep2.worktrees_removed, 1);
        assert!(!wt.exists());
        assert!(user_dir.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_worktree_removes_clean_merged_and_preserves_dirty_source_only_pruning_ignored_caches() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = temp_root("gitwt");
        let repo = root.join("repo");
        let worktrees = root.join("worktrees");
        fs::create_dir_all(&repo).unwrap();
        let run_git = |cwd: &Path, args: &[&str]| {
            let st = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&st.stderr)
            );
        };
        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        fs::write(repo.join("lib.rs"), "pub fn a() {}\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        // 1. Clean detached worktree (no edits, no unique commits) -> auto-removed!
        let clean_wt = worktrees.join("sub-11111111");
        fs::create_dir_all(&worktrees).unwrap();
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                &clean_wt.display().to_string(),
                "HEAD",
            ],
        );

        // 2. Dirty worktree with uncommitted source edit + ignored target/ -> keep source, prune target/!
        let dirty_wt = worktrees.join("sub-22222222");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                &dirty_wt.display().to_string(),
                "HEAD",
            ],
        );
        fs::write(dirty_wt.join("lib.rs"), "pub fn edited() {}\n").unwrap();
        fs::create_dir_all(dirty_wt.join("target/debug")).unwrap();
        fs::write(dirty_wt.join("target/debug/blob"), vec![2u8; 2048]).unwrap();

        let cfg = RetentionConfig {
            sessions_dir: root.join("sessions"),
            worktrees_dir: worktrees,
            media_dir: root.join("media"),
            stamp_path: root.join(".last-cleanup"),
            retention_days: 30,
            worktree_cleanup_hours: 24,
            debug_log_days: 7,
            active_session_ids: HashSet::new(),
            active_worktree_dirs: HashSet::new(),
        };
        let rep = run_retention_sweep_at(&cfg, now_unix_u64() + 48 * 3600);
        assert_eq!(rep.worktrees_removed, 1);
        assert_eq!(rep.build_caches_pruned, 1);
        assert!(
            !clean_wt.exists(),
            "clean merged worktree should be removed"
        );
        assert!(
            dirty_wt.join("lib.rs").is_file(),
            "dirty source must be preserved"
        );
        assert!(
            !dirty_wt.join("target").exists(),
            "git-ignored target/ should be pruned"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_sessions_never_deletes_root_chats_and_cleans_debug_logs_and_expired_subagents() {
        let root = temp_root("sess");
        let proj = root.join("sessions/proj-1");
        let root_sess = proj.join("s-root0001");
        let old_sub = proj.join("s-sub00001");
        fs::create_dir_all(&root_sess).unwrap();
        fs::create_dir_all(&old_sub).unwrap();

        let old_ts = "2025-01-01T00:00:00Z";
        let mk_meta = |id: &str, parent: Option<&str>| {
            serde_json::json!({
                "id": id,
                "title": id,
                "cwd": "/tmp/demo",
                "created_at": old_ts,
                "updated_at": old_ts,
                "agent_path": "/tmp/default.agent",
                "parent_session_id": parent,
                "active_wal": "/tmp/main.wal.jsonl",
                "approval_policy": "ask"
            })
            .to_string()
        };
        fs::write(root_sess.join("meta.json"), mk_meta("s-root0001", None)).unwrap();
        fs::write(root_sess.join("acp-bridge.jsonl"), "debug\n").unwrap();
        fs::write(
            old_sub.join("meta.json"),
            mk_meta("s-sub00001", Some("s-root0001")),
        )
        .unwrap();

        let cfg = RetentionConfig {
            sessions_dir: root.join("sessions"),
            worktrees_dir: root.join("worktrees"),
            media_dir: root.join("media"),
            stamp_path: root.join(".last-cleanup"),
            retention_days: 30,
            worktree_cleanup_hours: 24,
            debug_log_days: 7,
            active_session_ids: HashSet::new(),
            active_worktree_dirs: HashSet::new(),
        };
        let rep = run_retention_sweep_at(&cfg, now_unix_u64());
        assert_eq!(rep.debug_logs_removed, 1);
        assert_eq!(rep.subagent_sessions_pruned, 1);
        assert!(
            root_sess.join("meta.json").is_file(),
            "root conversation must NEVER be deleted"
        );
        assert!(
            !root_sess.join("acp-bridge.jsonl").exists(),
            "stale debug log should be removed"
        );
        assert!(
            !old_sub.exists(),
            "expired delegated subagent should be pruned"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
