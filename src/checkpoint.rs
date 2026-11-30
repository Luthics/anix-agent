//! Session-private shadow Git tree checkpoints for file-level `/rewind` (Layer 3).
//!
//! Uses an isolated bare repository under `<session_dir>/checkpoints.git` with temporary
//! `GIT_INDEX_FILE` + `GIT_DIR` + `GIT_WORK_TREE`, NEVER renaming or mutating the user's
//! project `.git` directory, index, HEAD, or stash. Works identically inside Git repositories
//! and plain non-Git directories (gracefully skipping if `git` is unavailable or `cwd` is `/`
//! or `$HOME`).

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

const DEFAULT_EXCLUDES: &str = "\
.git
.git/
target/
node_modules/
.next/
.nuxt/
dist/
build/
.venv/
venv/
__pycache__/
.pytest_cache/
.mypy_cache/
.cache/
*.sock
*.pid
";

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

    fn excludes_path(&self) -> PathBuf {
        self.session_dir.join("checkpoints.excludes")
    }

    fn index_json_path(&self) -> PathBuf {
        self.session_dir.join("checkpoints.json")
    }

    /// Guard against snapshotting `/` or the user's entire `$HOME` directory.
    pub fn is_safe_workspace(&self) -> bool {
        let cwd_canon = fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
        let home_canon = fs::canonicalize(&self.home_dir).unwrap_or_else(|_| self.home_dir.clone());
        cwd_canon != Path::new("/") && cwd_canon != home_canon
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
    /// Returns `Ok(None)` when `cwd` is `/` or `$HOME` (deliberately skipped).
    pub fn capture(
        &self,
        before_leaf: Option<u64>,
        label: &str,
    ) -> Result<Option<CheckpointRecord>, String> {
        if !self.is_safe_workspace() {
            return Ok(None);
        }
        self.ensure_shadow_repo()?;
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
            return Err("refusing to restore files in `/` or `$HOME`".into());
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

        let diff_bytes = self.run_git_raw(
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
        )?;
        let (to_restore, to_delete) = parse_nul_diff_tree(&diff_bytes);

        if !to_restore.is_empty() {
            let tmp_idx = self.temp_index_path();
            let res = (|| -> Result<(), String> {
                self.run_git_raw(&["read-tree", target_tree_sha], Some(&tmp_idx))?;
                for chunk in to_restore.chunks(200) {
                    let mut args: Vec<&str> = vec!["checkout-index", "-f", "--"];
                    for p in chunk {
                        args.push(p.as_str());
                    }
                    self.run_git_raw(&args, Some(&tmp_idx))?;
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
            )?;
            if !out.success {
                return Err(format!("git init --bare failed: {}", out.stderr.trim()));
            }
        }
        let exc = self.excludes_path();
        if !exc.is_file() {
            fs::write(&exc, DEFAULT_EXCLUDES)
                .map_err(|e| format!("failed writing excludes file: {e}"))?;
        }
        Ok(())
    }

    fn temp_index_path(&self) -> PathBuf {
        self.session_dir.join(format!(
            ".ckpt-idx-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ))
    }

    fn snapshot_current_tree(&self) -> Result<String, String> {
        let tmp_idx = self.temp_index_path();
        let res = (|| -> Result<String, String> {
            self.run_git_raw(&["add", "-A", "--", "."], Some(&tmp_idx))?;
            let out = self.run_git_raw(&["write-tree"], Some(&tmp_idx))?;
            let sha = String::from_utf8_lossy(&out).trim().to_owned();
            if sha.len() < 7 {
                return Err(format!("unexpected git write-tree output: `{sha}`"));
            }
            Ok(sha)
        })();
        let _ = fs::remove_file(&tmp_idx);
        res
    }

    fn run_git_raw(&self, args: &[&str], index_file: Option<&Path>) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.cwd)
            .env("GIT_DIR", self.shadow_git_dir())
            .env("GIT_WORK_TREE", &self.cwd)
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args([
                "-c",
                &format!("core.excludesFile={}", self.excludes_path().display()),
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
        let out = run_cmd_with_timeout(&mut cmd, GIT_OP_TIMEOUT)?;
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

struct CmdOut {
    success: bool,
    stdout: Vec<u8>,
    stderr: String,
}

fn run_cmd_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<CmdOut, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning git: {e}"))?;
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
                    let _ = out_h.join();
                    let _ = err_h.join();
                    return Err(format!("git timed out after {}ms", timeout.as_millis()));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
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
                if seg == ".git" {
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
        let base = PathBuf::from(format!(
            "/tmp/ax-ckpt-git-{}",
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

        let store = CheckpointStore::new(
            sess.clone(),
            repo.clone(),
            PathBuf::from("/nonexistent-home"),
        );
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
    fn shadow_git_checkpoint_works_in_plain_non_git_directory() {
        let base = PathBuf::from(format!(
            "/tmp/ax-ckpt-nogit-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let work = base.join("plain");
        let sess = base.join("session");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("notes.md"), "hello v1\n").unwrap();

        let store = CheckpointStore::new(sess, work.clone(), PathBuf::from("/nonexistent-home"));
        let ck = store.capture(None, "fresh").unwrap().expect("captured");

        fs::write(work.join("notes.md"), "corrupted\n").unwrap();
        fs::write(work.join("temp.txt"), "junk\n").unwrap();

        let res = store.restore_tree(&ck.tree_sha).unwrap();
        assert_eq!(res.restored_files, 1);
        assert_eq!(res.deleted_files, 1);
        assert_eq!(
            fs::read_to_string(work.join("notes.md")).unwrap(),
            "hello v1\n"
        );
        assert!(!work.join("temp.txt").exists());
        assert!(
            !work.join(".git").exists(),
            "must never create .git inside cwd"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
