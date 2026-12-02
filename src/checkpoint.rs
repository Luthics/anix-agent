//! Session-private shadow Git tree checkpoints for file-level `/rewind` (Layer 3).
//!
//! Uses an isolated bare repository under `<session_dir>/checkpoints.git` with temporary
//! `GIT_INDEX_FILE` + `GIT_DIR` + `GIT_WORK_TREE`, NEVER renaming or mutating the user's
//! project `.git` directory, index, HEAD, or stash.
//!
//! Safety boundaries:
//! - Enabled **only** inside a real Git repository (non-Git directories are skipped with
//!   zero subprocesses and zero disk writes).
//! - Refuses filesystem/drive roots (`/`, `C:\`, `\\?\C:\`, WSL `/mnt/<drive>`), `$HOME`,
//!   and any ancestor of `$HOME` or `session_dir` (preventing recursive self-packing).
//! - Pre-flights candidate files via read-only `git ls-files` before creating or writing
//!   to `checkpoints.git`: skips individual files larger than `MAX_SINGLE_FILE_BYTES`,
//!   ignores embedded repos/sockets/FIFOs, and aborts cleanly if file count or total
//!   bytes exceed hard caps.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::session::{ensure_dir_0700, now_rfc3339};

const GIT_OP_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_CHECKPOINT_RECORDS: usize = 100;
const MAX_SINGLE_FILE_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB
const MAX_SNAPSHOT_FILES: usize = 10_000;
const MAX_SNAPSHOT_TOTAL_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB

const DEFAULT_EXCLUDE_PATTERNS: &[&str] = &[
    ".git",
    ".git/",
    "checkpoints.git",
    "checkpoints.git/",
    "target/",
    "node_modules/",
    ".next/",
    ".nuxt/",
    "dist/",
    "build/",
    ".venv/",
    "venv/",
    "__pycache__/",
    ".pytest_cache/",
    ".mypy_cache/",
    ".cache/",
    "*.sock",
    "*.pid",
];

/// Single workspace file-tree checkpoint linked to a conversation prompt boundary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointRecord {
    pub id: String,
    /// WAL leaf ID immediately BEFORE the user prompt was sent (`RewindPoint.before_leaf`).
    pub before_leaf: Option<u64>,
    pub label: String,
    pub tree_sha: String,
    pub ts: String,
}

/// Persistent per-session checkpoint index stored at `<session_dir>/checkpoints.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckpointIndex {
    #[serde(default)]
    pub records: Vec<CheckpointRecord>,
}

/// Summary returned after surgically restoring workspace files to a checkpoint tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreSummary {
    pub restored_files: usize,
    pub deleted_files: usize,
    pub safety_snapshot_sha: Option<String>,
}

/// Session-scoped shadow Git snapshot store.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    session_dir: PathBuf,
    cwd: PathBuf,
    home_dir: PathBuf,
}

impl CheckpointStore {
    pub fn new(session_dir: PathBuf, cwd: PathBuf, home_dir: PathBuf) -> Self {
        Self {
            session_dir,
            cwd,
            home_dir,
        }
    }

    fn shadow_git_dir(&self) -> PathBuf {
        self.session_dir.join("checkpoints.git")
    }

    fn index_json_path(&self) -> PathBuf {
        self.session_dir.join("checkpoints.json")
    }

    /// Check that `cwd` is inside a real Git repository and neither `cwd` nor its Git root
    /// is a drive/filesystem root, `$HOME`, or an ancestor of `$HOME` / `session_dir`.
    pub fn is_safe_workspace(&self) -> bool {
        let Some(git_root) = find_git_root(&self.cwd) else {
            return false;
        };
        let cwd_canon = canonicalize_best_effort(&self.cwd);
        let root_canon = canonicalize_best_effort(&git_root);
        let home_canon = canonicalize_best_effort(&self.home_dir);
        let session_canon = canonicalize_best_effort(&self.session_dir);

        for candidate in [&cwd_canon, &root_canon] {
            if is_root_or_mount_root(candidate) {
                return false;
            }
            if path_starts_with_normalized(&home_canon, candidate) {
                return false;
            }
            if path_starts_with_normalized(&session_canon, candidate) {
                return false;
            }
        }
        true
    }

    /// Load all persisted checkpoints for this session (empty if none exist yet).
    pub fn load_index(&self) -> CheckpointIndex {
        let path = self.index_json_path();
        let Ok(raw) = fs::read_to_string(path) else {
            return CheckpointIndex::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// Find the checkpoint captured immediately prior to a rewind point (`before_leaf`).
    pub fn find_for_before_leaf(&self, before_leaf: Option<u64>) -> Option<CheckpointRecord> {
        let idx = self.load_index();
        idx.records
            .iter()
            .rev()
            .find(|r| r.before_leaf == before_leaf && r.label != "pre-rewind")
            .cloned()
    }

    /// Return the set of `before_leaf` keys that have a captured file checkpoint.
    pub fn available_before_leaves(&self) -> HashSet<Option<u64>> {
        self.load_index()
            .records
            .into_iter()
            .filter(|r| r.label != "pre-rewind")
            .map(|r| r.before_leaf)
            .collect()
    }

    /// Capture a shadow Git tree snapshot of `cwd` and append it to `checkpoints.json`.
    ///
    /// Returns `Ok(None)` when `cwd` is not a safe Git workspace (deliberately skipped with
    /// zero disk writes).
    pub fn capture(
        &self,
        before_leaf: Option<u64>,
        label: &str,
    ) -> Result<Option<CheckpointRecord>, String> {
        if !self.is_safe_workspace() {
            return Ok(None);
        }
        let tree_sha = self.snapshot_current_tree()?;
        let record = CheckpointRecord {
            id: format!("ck-{}", &Uuid::new_v4().simple().to_string()[..8]),
            before_leaf,
            label: label.to_owned(),
            tree_sha,
            ts: now_rfc3339(),
        };

        let mut idx = self.load_index();
        // Avoid duplicate records for the exact same `(before_leaf, label, tree_sha)`.
        let dup = idx.records.last().is_some_and(|prev| {
            prev.before_leaf == record.before_leaf
                && prev.label == record.label
                && prev.tree_sha == record.tree_sha
        });
        if !dup {
            idx.records.push(record.clone());
            if idx.records.len() > MAX_CHECKPOINT_RECORDS {
                let excess = idx.records.len() - MAX_CHECKPOINT_RECORDS;
                idx.records.drain(0..excess);
            }
            self.save_index(&idx)
                .map_err(|e| format!("failed saving checkpoints.json: {e}"))?;
        }
        Ok(Some(record))
    }

    /// Surgically restore `cwd` files to `target_tree_sha`.
    ///
    /// Takes an automatic `pre-rewind` safety snapshot first so the user can undo a restore,
    /// then diffs `cur_tree -> target_tree` and only touches modified/created/deleted tracked
    /// workspace files — never touching `.git/` or ignored build directories (`target/`, etc.).
    pub fn restore_tree(&self, target_tree_sha: &str) -> Result<RestoreSummary, String> {
        if !self.is_safe_workspace() {
            return Err("refusing to restore files outside a safe Git workspace".into());
        }
        self.ensure_shadow_repo()?;
        let safety_rec = self.capture(None, "pre-rewind")?;
        let cur_tree = match safety_rec {
            Some(ref r) => r.tree_sha.clone(),
            None => self.snapshot_current_tree()?,
        };
        let safety_sha = safety_rec.map(|r| r.tree_sha);

        if cur_tree == target_tree_sha {
            return Ok(RestoreSummary {
                restored_files: 0,
                deleted_files: 0,
                safety_snapshot_sha: safety_sha,
            });
        }

        let diff_bytes = self.run_shadow_git(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-status",
                &cur_tree,
                target_tree_sha,
            ],
            None,
            None,
        )?;
        let (to_restore, to_delete) = parse_nul_diff_tree(&diff_bytes);

        if !to_restore.is_empty() {
            let tmp_idx = self.temp_index_path();
            let res = (|| -> Result<(), String> {
                self.run_shadow_git(&["read-tree", target_tree_sha], Some(&tmp_idx), None)?;
                for chunk in to_restore.chunks(200) {
                    let mut args: Vec<&str> = vec!["checkout-index", "-f", "--"];
                    for p in chunk {
                        args.push(p.as_str());
                    }
                    self.run_shadow_git(&args, Some(&tmp_idx), None)?;
                }
                Ok(())
            })();
            let _ = fs::remove_file(&tmp_idx);
            res?;
        }

        let mut deleted_files = 0usize;
        for rel in &to_delete {
            if !is_safe_rel_path(rel) {
                continue;
            }
            let full = self.cwd.join(rel);
            if full.symlink_metadata().is_ok() {
                if full.is_dir()
                    && !full
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_symlink())
                {
                    let _ = fs::remove_dir_all(&full);
                } else if fs::remove_file(&full).is_ok() {
                    deleted_files += 1;
                }
                prune_empty_parents(&self.cwd, full.parent());
            }
        }

        Ok(RestoreSummary {
            restored_files: to_restore.len(),
            deleted_files,
            safety_snapshot_sha: safety_sha,
        })
    }

    fn ensure_shadow_repo(&self) -> Result<(), String> {
        ensure_dir_0700(&self.session_dir).map_err(|e| e.to_string())?;
        let shadow = self.shadow_git_dir();
        if !shadow.join("HEAD").is_file() {
            let out = run_cmd_with_timeout(
                Command::new("git").args([
                    "init",
                    "--bare",
                    "--quiet",
                    &shadow.display().to_string(),
                ]),
                GIT_OP_TIMEOUT,
                None,
            )?;
            if !out.success {
                return Err(format!("git init --bare failed: {}", out.stderr.trim()));
            }
        }
        Ok(())
    }

    fn temp_index_path(&self) -> PathBuf {
        self.session_dir.join(format!(
            ".ckpt-idx-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ))
    }

    /// List snapshotable files in `cwd` using the repo's own `.gitignore` (read-only) plus
    /// default excludes and strict per-file / file-count / total-byte caps.
    ///
    /// Runs completely before touching `checkpoints.git`, so oversized workspaces leave
    /// zero bytes on disk.
    fn collect_snapshot_paths(&self) -> Result<Vec<String>, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args([
                "-c",
                "core.quotepath=false",
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ]);
        for pat in DEFAULT_EXCLUDE_PATTERNS {
            cmd.args(["-x", pat]);
        }

        let out = run_cmd_with_timeout(&mut cmd, GIT_OP_TIMEOUT, None)?;
        if !out.success {
            return Err(format!("git ls-files failed: {}", out.stderr.trim()));
        }

        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        let mut total_bytes: u64 = 0;

        for raw in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let rel = String::from_utf8_lossy(raw).into_owned();
            if rel.ends_with('/') || !is_safe_rel_path(&rel) || !seen.insert(rel.clone()) {
                continue;
            }
            let full = self.cwd.join(&rel);
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_dir() || (!ft.is_file() && !ft.is_symlink()) {
                continue;
            }
            if ft.is_file() {
                let len = meta.len();
                if len > MAX_SINGLE_FILE_BYTES {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(len);
                if total_bytes > MAX_SNAPSHOT_TOTAL_BYTES {
                    return Err(format!(
                        "workspace exceeds {} MiB snapshot cap",
                        MAX_SNAPSHOT_TOTAL_BYTES / (1024 * 1024)
                    ));
                }
            }
            paths.push(rel);
            if paths.len() > MAX_SNAPSHOT_FILES {
                return Err(format!(
                    "workspace exceeds {MAX_SNAPSHOT_FILES} snapshotable files cap"
                ));
            }
        }
        Ok(paths)
    }

    fn snapshot_current_tree(&self) -> Result<String, String> {
        let paths = self.collect_snapshot_paths()?;
        self.ensure_shadow_repo()?;

        let tmp_idx = self.temp_index_path();
        let res = (|| -> Result<String, String> {
            if !paths.is_empty() {
                let mut stdin_buf = Vec::new();
                for p in &paths {
                    stdin_buf.extend_from_slice(p.as_bytes());
                    stdin_buf.push(0);
                }
                self.run_shadow_git(
                    &["update-index", "--add", "--replace", "-z", "--stdin"],
                    Some(&tmp_idx),
                    Some(&stdin_buf),
                )?;
            }
            let out = self.run_shadow_git(&["write-tree"], Some(&tmp_idx), None)?;
            let sha = String::from_utf8_lossy(&out).trim().to_owned();
            if sha.len() < 7 {
                return Err(format!("unexpected git write-tree output: `{sha}`"));
            }
            Ok(sha)
        })();
        let _ = fs::remove_file(&tmp_idx);
        res
    }

    fn run_shadow_git(
        &self,
        args: &[&str],
        index_file: Option<&Path>,
        stdin_bytes: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.cwd)
            .env("GIT_DIR", self.shadow_git_dir())
            .env("GIT_WORK_TREE", &self.cwd)
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.quotepath=false",
                "-c",
                "advice.addEmbeddedRepo=false",
            ])
            .args(args);
        if let Some(idx) = index_file {
            cmd.env("GIT_INDEX_FILE", idx);
        }
        let out = run_cmd_with_timeout(&mut cmd, GIT_OP_TIMEOUT, stdin_bytes)?;
        if !out.success {
            return Err(format!(
                "git {} failed: {}",
                args.first().copied().unwrap_or(""),
                out.stderr.trim()
            ));
        }
        Ok(out.stdout)
    }

    fn save_index(&self, idx: &CheckpointIndex) -> io::Result<()> {
        ensure_dir_0700(&self.session_dir)?;
        let tmp = self.session_dir.join(format!(
            ".ckpt-json-{}.tmp",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let mut json = serde_json::to_string_pretty(idx)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        json.push('\n');
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_data()?;
        drop(f);
        fs::rename(&tmp, self.index_json_path()).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

/// Walk up from `dir` to locate the enclosing Git repository root (`.git` dir or worktree file).
fn find_git_root(dir: &Path) -> Option<PathBuf> {
    let start = canonicalize_best_effort(dir);
    for ancestor in start.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Canonicalize `path` even when leaf components (like a brand-new `session_dir`) do not yet exist.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return strip_windows_verbatim(&c);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut base) = fs::canonicalize(parent) {
            base = strip_windows_verbatim(&base);
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cur = parent;
    }
    strip_windows_verbatim(path)
}

fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Returns true for filesystem/drive roots (`/`, `C:\`, `\\?\C:\`), WSL drive roots (`/mnt/c`),
/// and top-level macOS `/Volumes/<vol>` mount roots.
fn is_root_or_mount_root(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let comps: Vec<&std::ffi::OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if comps.is_empty() {
        return true;
    }
    // WSL Windows drive mounts: `/mnt` or `/mnt/<single-letter>`
    if comps[0] == "mnt"
        && (comps.len() == 1
            || (comps.len() == 2
                && comps[1]
                    .to_str()
                    .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic())))
    {
        return true;
    }
    // macOS volume roots: `/Volumes` or `/Volumes/<name>`
    if comps[0] == "Volumes" && comps.len() <= 2 {
        return true;
    }
    false
}

fn path_starts_with_normalized(path: &Path, base: &Path) -> bool {
    #[cfg(windows)]
    {
        let norm = |p: &Path| {
            let s = strip_windows_verbatim(p)
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            let trimmed = s.trim_end_matches('\\');
            if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
                format!("{trimmed}\\")
            } else {
                trimmed.to_owned()
            }
        };
        let p = norm(path);
        let b = norm(base);
        if p == b {
            return true;
        }
        let prefix = if b.ends_with('\\') {
            b
        } else {
            format!("{b}\\")
        };
        p.starts_with(&prefix)
    }
    #[cfg(not(windows))]
    {
        path.starts_with(base)
    }
}

struct CmdOut {
    success: bool,
    stdout: Vec<u8>,
    stderr: String,
}

fn run_cmd_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    stdin_bytes: Option<&[u8]>,
) -> Result<CmdOut, String> {
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning git: {e}"))?;

    let in_h = if let Some(bytes) = stdin_bytes {
        let mut in_pipe = child.stdin.take();
        let owned = bytes.to_vec();
        Some(thread::spawn(move || {
            if let Some(ref mut p) = in_pipe {
                let _ = p.write_all(&owned);
            }
        }))
    } else {
        None
    };

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_h = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = io::Read::read_to_end(p, &mut buf);
        }
        buf
    });
    let err_h = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut p) = err_pipe {
            let _ = io::Read::read_to_string(p, &mut buf);
        }
        buf
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(h) = in_h {
                    let _ = h.join();
                }
                let stdout = out_h.join().unwrap_or_default();
                let stderr = err_h.join().unwrap_or_default();
                return Ok(CmdOut {
                    success: status.success(),
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = in_h {
                        let _ = h.join();
                    }
                    let _ = out_h.join();
                    let _ = err_h.join();
                    return Err(format!("git timed out after {}ms", timeout.as_millis()));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = in_h {
                    let _ = h.join();
                }
                return Err(format!("git wait error: {e}"));
            }
        }
    }
}

fn parse_nul_diff_tree(raw: &[u8]) -> (Vec<String>, Vec<String>) {
    let mut to_restore = Vec::new();
    let mut to_delete = Vec::new();
    let mut parts = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    while let Some(status_bytes) = parts.next() {
        let Some(path_bytes) = parts.next() else {
            break;
        };
        let status = String::from_utf8_lossy(status_bytes);
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        if !is_safe_rel_path(&path) {
            continue;
        }
        match status.chars().next() {
            Some('A' | 'M' | 'T') => to_restore.push(path),
            Some('D') => to_delete.push(path),
            _ => {}
        }
    }
    (to_restore, to_delete)
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    let p = Path::new(rel);
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                if seg == ".git" || seg == "checkpoints.git" {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn prune_empty_parents(root: &Path, mut dir: Option<&Path>) {
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        if fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_git_checkpoint_restores_inside_real_git_repo_without_touching_dot_git() {
        let base = std::env::temp_dir().join(format!(
            "ax-ckpt-git-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let repo = base.join("repo");
        let sess = base.join("session");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("target")).unwrap();

        // Initialize a real user Git repo with one commit.
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "--quiet"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        fs::write(
            repo.join("src/main.rs"),
            "fn main() { println!(\"v1\"); }\n",
        )
        .unwrap();
        fs::write(repo.join("keep.txt"), "original keep\n").unwrap();
        fs::write(repo.join("target/build.bin"), "keep build artifact").unwrap();
        run_git(&["add", "src/main.rs", "keep.txt"]);
        run_git(&["commit", "-m", "init", "--quiet"]);
        let head_before = String::from_utf8(
            Command::new("git")
                .current_dir(&repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        let store = CheckpointStore::new(sess.clone(), repo.clone(), base.join("fake-home"));
        let ck1 = store
            .capture(Some(3), "prompt 1")
            .unwrap()
            .expect("captured ck1");

        // Mutate tracked file, delete keep.txt, create new file, modify ignored target artifact.
        fs::write(
            repo.join("src/main.rs"),
            "fn main() { panic!(\"broken\"); }\n",
        )
        .unwrap();
        fs::remove_file(repo.join("keep.txt")).unwrap();
        fs::create_dir_all(repo.join("extra/sub")).unwrap();
        fs::write(repo.join("extra/sub/new.txt"), "unwanted\n").unwrap();
        fs::write(repo.join("target/build.bin"), "newer build artifact").unwrap();

        let summary = store.restore_tree(&ck1.tree_sha).unwrap();
        assert_eq!(summary.restored_files, 2); // src/main.rs + keep.txt
        assert_eq!(summary.deleted_files, 1); // extra/sub/new.txt
        assert!(summary.safety_snapshot_sha.is_some());

        assert_eq!(
            fs::read_to_string(repo.join("src/main.rs")).unwrap(),
            "fn main() { println!(\"v1\"); }\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("keep.txt")).unwrap(),
            "original keep\n"
        );
        assert!(!repo.join("extra/sub/new.txt").exists());
        assert!(!repo.join("extra").exists()); // empty parent pruned cleanly
        // Ignored build artifact MUST remain untouched!
        assert_eq!(
            fs::read_to_string(repo.join("target/build.bin")).unwrap(),
            "newer build artifact"
        );
        // User's `.git` HEAD and status MUST remain completely intact!
        let head_after = String::from_utf8(
            Command::new("git")
                .current_dir(&repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(head_before, head_after);

        // Safety pre-rewind snapshot lets us undo the rewind itself!
        let redo = store
            .restore_tree(summary.safety_snapshot_sha.as_deref().unwrap())
            .unwrap();
        assert_eq!(redo.restored_files, 2);
        assert_eq!(
            fs::read_to_string(repo.join("src/main.rs")).unwrap(),
            "fn main() { panic!(\"broken\"); }\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn skips_non_git_directories_without_creating_shadow_repo() {
        let base = std::env::temp_dir().join(format!(
            "ax-ckpt-nogit-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let work = base.join("plain");
        let sess = base.join("session");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("notes.md"), "hello v1\n").unwrap();

        let store = CheckpointStore::new(sess.clone(), work.clone(), base.join("fake-home"));
        assert!(!store.is_safe_workspace());
        assert!(store.capture(None, "fresh").unwrap().is_none());
        assert!(
            !sess.join("checkpoints.git").exists(),
            "must never create checkpoints.git outside a Git repo"
        );
        assert!(!work.join(".git").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn blocks_unsafe_ancestors_and_skips_oversized_files() {
        let base = std::env::temp_dir().join(format!(
            "ax-ckpt-guard-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(["init", "--quiet"])
                .status()
                .unwrap()
                .success()
        );

        // Self-contained session_dir inside cwd must be rejected even inside a Git repo.
        let nested_sess = repo.join(".anix-sessions/s1");
        let self_contained =
            CheckpointStore::new(nested_sess.clone(), repo.clone(), base.join("fake-home"));
        assert!(!self_contained.is_safe_workspace());
        assert!(self_contained.capture(None, "blocked").unwrap().is_none());
        assert!(!nested_sess.exists());

        // Repo at `$HOME` (or ancestor of `$HOME`) must be rejected.
        let home_inside_repo = repo.join("users/alice");
        let ancestor_of_home =
            CheckpointStore::new(base.join("sess-home"), repo.clone(), home_inside_repo);
        assert!(!ancestor_of_home.is_safe_workspace());

        // Root / WSL mount root guard.
        assert!(is_root_or_mount_root(Path::new("/")));
        assert!(is_root_or_mount_root(Path::new("/mnt/c")));
        assert!(!is_root_or_mount_root(Path::new("/mnt/c/projects/app")));

        // Oversized single file (> MAX_SINGLE_FILE_BYTES) is skipped cleanly and untouched on restore.
        let sess = base.join("session");
        fs::write(repo.join("small.txt"), "v1\n").unwrap();
        let big_path = repo.join("huge.bin");
        let big_file = fs::File::create(&big_path).unwrap();
        big_file.set_len(MAX_SINGLE_FILE_BYTES + 1024).unwrap();
        drop(big_file);

        let store = CheckpointStore::new(sess.clone(), repo.clone(), base.join("fake-home"));
        let ck = store.capture(Some(1), "with big file").unwrap().unwrap();
        fs::write(repo.join("small.txt"), "v2\n").unwrap();
        let sum = store.restore_tree(&ck.tree_sha).unwrap();
        assert_eq!(sum.restored_files, 1);
        assert_eq!(sum.deleted_files, 0);
        assert_eq!(fs::read_to_string(repo.join("small.txt")).unwrap(), "v1\n");
        assert!(
            big_path.exists(),
            "skipped large file must never be deleted during restore"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
