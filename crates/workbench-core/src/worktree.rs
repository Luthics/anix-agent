//! Per-worker filesystem isolation for `/spawn --worktree` (Git worktree) and
//! `/spawn --copy` (CoW directory snapshot for non-Git workspaces).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_COW_COPY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_COW_COPY_FILES: usize = 5_000;

const COPY_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".next",
    ".nuxt",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
];

/// Isolation strategy attached to a spawned background worker.
#[derive(Debug, Clone, Default)]
pub enum WorkerIsolation {
    #[default]
    Shared,
    GitWorktree {
        repo_root: PathBuf,
        worktree_root: PathBuf,
        worker_cwd: PathBuf,
        base_head: String,
    },
    CowCopy {
        path: PathBuf,
    },
}

impl WorkerIsolation {
    pub fn short_badge(&self) -> &'static str {
        match self {
            Self::Shared => "",
            Self::GitWorktree { .. } => " [wt]",
            Self::CowCopy { .. } => " [copy]",
        }
    }

    pub fn worker_cwd<'a>(&'a self, fallback: &'a Path) -> &'a Path {
        match self {
            Self::Shared => fallback,
            Self::GitWorktree { worker_cwd, .. } => worker_cwd,
            Self::CowCopy { path } => path,
        }
    }
}

/// Outcome of inspecting/cleaning a worker's isolated workspace when it exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationExitStatus {
    None,
    WorktreeCleaned,
    WorktreePreserved {
        path: PathBuf,
        changed_files: usize,
        commits_ahead: usize,
    },
    CopyPreserved {
        path: PathBuf,
    },
}

/// Return `true` when `cwd` points to an Anix-managed delegated subagent worktree
/// (`.../anix/worktrees/sub-<id>`).
pub fn is_managed_worktree_path(cwd: &Path) -> bool {
    let raw = cwd.to_string_lossy().replace('\\', "/");
    let trimmed = raw.trim_end_matches('/');
    let Some(pos) = trimmed.rfind("/anix/worktrees/") else {
        return false;
    };
    let tail = &trimmed[pos + "/anix/worktrees/".len()..];
    tail.starts_with("sub-") && !tail.contains('/')
}

/// Synthesize a unified diff view for an untracked (`??`) file (binary-safe and line-capped).
pub fn synthesize_untracked_diff(full_path: &Path, rel_path: &str, max_lines: usize) -> String {
    let Ok(bytes) = fs::read(full_path) else {
        return String::new();
    };
    if bytes.is_empty() {
        return format!(
            "diff --git a/{rel_path} b/{rel_path}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel_path}\n"
        );
    }
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return format!(
            "diff --git a/{rel_path} b/{rel_path}\nnew file mode 100644\nBinary file ({} bytes)\n",
            bytes.len()
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = text.lines().collect();
    let shown = all_lines.len().min(max_lines);
    let mut out = format!(
        "diff --git a/{rel_path} b/{rel_path}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel_path}\n@@ -0,0 +1,{shown} @@\n"
    );
    for l in &all_lines[..shown] {
        out.push('+');
        out.push_str(l);
        out.push('\n');
    }
    if all_lines.len() > shown {
        out.push_str(&format!(
            "  … +{} more lines omitted\n",
            all_lines.len() - shown
        ));
    }
    out
}

/// Lightweight, zero-subprocess Git branch reader walking upward from `cwd` to `.git/HEAD`.
/// Handles standard repositories, linked worktrees, and submodules (`gitdir: ...`).
pub fn detect_git_branch(cwd: &Path) -> Option<String> {
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            fs::read_to_string(&dot_git)
                .ok()
                .and_then(|raw| {
                    raw.trim()
                        .strip_prefix("gitdir:")
                        .map(str::trim)
                        .map(ToOwned::to_owned)
                })
                .map(|rel| {
                    let p = Path::new(&rel);
                    if p.is_absolute() {
                        p.join("HEAD")
                    } else {
                        dir.join(p).join("HEAD")
                    }
                })
        } else {
            None
        };
        if let Some(hp) = head_path
            && let Ok(head) = fs::read_to_string(hp)
        {
            let trimmed = head.trim();
            if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
                return Some(branch.to_owned());
            }
            if trimmed.chars().count() >= 7 {
                return Some(trimmed.chars().take(7).collect());
            }
        }
        cur = dir.parent();
    }
    None
}

/// Lightweight Git worktree dirty check (skips spawning `git` outside Git repositories).
pub fn detect_git_dirty(cwd: &Path, include_untracked: bool) -> bool {
    if detect_git_branch(cwd).is_none() {
        return false;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).args(["status", "--porcelain"]);
    if !include_untracked {
        cmd.arg("--untracked-files=no");
    }
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|out| out.status.success() && !out.stdout.is_empty())
        .unwrap_or(false)
}

/// Return `(branch, dirty)` for `cwd` (including untracked files in `dirty`).
pub fn detect_git_status(cwd: &Path) -> (Option<String>, bool) {
    let branch = detect_git_branch(cwd);
    let dirty = branch.is_some() && detect_git_dirty(cwd, true);
    (branch, dirty)
}

/// Create a new named branch worktree (`git worktree add -b <branch> <dest> HEAD`) and return the
/// canonical repository root.
pub fn create_named_git_worktree(
    base_cwd: &Path,
    dest: &Path,
    branch: &str,
) -> Result<PathBuf, String> {
    let top = Command::new("git")
        .arg("-C")
        .arg(base_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed checking git repository: {e}"))?;
    if !top.status.success() {
        return Err(
            "`workspace: worktree` requires a git repository (use `readonly` for non-git directories)"
                .to_owned(),
        );
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["worktree", "add", "-b", branch])
        .arg(dest)
        .arg("HEAD")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed spawning `git worktree add`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`git worktree add` failed: {}", stderr.trim()));
    }
    Ok(repo_root)
}

/// Create a detached `git worktree` under `dest` anchored to the current repository's `HEAD`.
///
/// Fails fast with an actionable hint when `cwd` is NOT inside a Git repository (never silently
/// falls back to sharing `cwd`).
pub fn create_git_worktree(cwd: &Path, dest: &Path) -> Result<WorkerIsolation, String> {
    let top_out = Command::new("git")
        .current_dir(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed invoking `git`: {e}"))?;
    if !top_out.status.success() {
        return Err(
            "cannot create `--worktree`: current directory is not inside a git repository (use `/spawn --copy ...` for isolated directory copy, or omit `--worktree` to share cwd)"
                .into(),
        );
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());
    let repo_canon = fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let head_out = Command::new("git")
        .current_dir(&repo_canon)
        .args(["rev-parse", "--verify", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed checking git HEAD: {e}"))?;
    if !head_out.status.success() {
        return Err(
            "cannot create `--worktree`: git repository has no commits yet (`HEAD` is unborn)"
                .into(),
        );
    }
    let base_head = String::from_utf8_lossy(&head_out.stdout).trim().to_owned();

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed creating worktrees dir: {e}"))?;
    }

    let add_out = Command::new("git")
        .current_dir(&repo_canon)
        .args([
            "worktree",
            "add",
            "--detach",
            &dest.display().to_string(),
            "HEAD",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed running `git worktree add`: {e}"))?;
    if !add_out.status.success() {
        return Err(format!(
            "`git worktree add` failed: {}",
            String::from_utf8_lossy(&add_out.stderr).trim()
        ));
    }

    let rel_sub = cwd_canon
        .strip_prefix(&repo_canon)
        .unwrap_or_else(|_| Path::new(""));
    let worker_cwd = if rel_sub.as_os_str().is_empty() {
        dest.to_path_buf()
    } else {
        let candidate = dest.join(rel_sub);
        if candidate.is_dir() {
            candidate
        } else {
            dest.to_path_buf()
        }
    };

    Ok(WorkerIsolation::GitWorktree {
        repo_root: repo_canon,
        worktree_root: dest.to_path_buf(),
        worker_cwd,
        base_head,
    })
}

/// Create an isolated Copy-on-Write workspace copy under `dest` (intended for non-Git folders).
///
/// Skips heavy build/VCS folders (`.git`, `target`, `node_modules`, etc.) and enforces a 64 MiB /
/// 5,000-file safety cap so large directories never stall or fill disk.
pub fn create_cow_copy(
    cwd: &Path,
    dest: &Path,
    home_dir: &Path,
) -> Result<WorkerIsolation, String> {
    let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let home_canon = fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf());
    if cwd_canon == Path::new("/") || cwd_canon == home_canon {
        return Err("refusing to `--copy` `/` or `$HOME`".into());
    }

    let mut total_bytes = 0u64;
    let mut total_files = 0usize;
    fs::create_dir_all(dest).map_err(|e| format!("failed creating copy dir: {e}"))?;
    if let Err(err) = copy_tree_bounded(&cwd_canon, dest, &mut total_bytes, &mut total_files) {
        let _ = fs::remove_dir_all(dest);
        return Err(err);
    }

    Ok(WorkerIsolation::CowCopy {
        path: dest.to_path_buf(),
    })
}

/// Inspect an isolated worker's workspace on exit: clean up untouched Git worktrees automatically,
/// and preserve any worktree with edits or commits so the user can review/merge.
pub fn finalize_isolation(iso: &WorkerIsolation) -> IsolationExitStatus {
    match iso {
        WorkerIsolation::Shared => IsolationExitStatus::None,
        WorkerIsolation::CowCopy { path } => {
            if path.is_dir() {
                IsolationExitStatus::CopyPreserved { path: path.clone() }
            } else {
                IsolationExitStatus::None
            }
        }
        WorkerIsolation::GitWorktree {
            repo_root,
            worktree_root,
            base_head,
            ..
        } => {
            if !worktree_root.is_dir() {
                return IsolationExitStatus::None;
            }
            let changed_files = Command::new("git")
                .current_dir(worktree_root)
                .args(["status", "--porcelain"])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count()
                })
                .unwrap_or(1);
            let commits_ahead = Command::new("git")
                .current_dir(worktree_root)
                .args(["rev-list", "--count", &format!("{base_head}..HEAD")])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<usize>()
                        .ok()
                })
                .unwrap_or(0);

            if changed_files == 0 && commits_ahead == 0 {
                let _ = Command::new("git")
                    .current_dir(repo_root)
                    .args([
                        "worktree",
                        "remove",
                        "--force",
                        &worktree_root.display().to_string(),
                    ])
                    .stdin(Stdio::null())
                    .output();
                IsolationExitStatus::WorktreeCleaned
            } else {
                IsolationExitStatus::WorktreePreserved {
                    path: worktree_root.clone(),
                    changed_files,
                    commits_ahead,
                }
            }
        }
    }
}

fn copy_tree_bounded(
    src: &Path,
    dst: &Path,
    total_bytes: &mut u64,
    total_files: &mut usize,
) -> Result<(), String> {
    let entries =
        fs::read_dir(src).map_err(|e| format!("failed reading `{}`: {e}", src.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path();
        let dst_path = dst.join(&name);

        let Ok(meta) = fs::symlink_metadata(&src_path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            if COPY_SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            fs::create_dir_all(&dst_path)
                .map_err(|e| format!("failed creating `{}`: {e}", dst_path.display()))?;
            copy_tree_bounded(&src_path, &dst_path, total_bytes, total_files)?;
        } else if ft.is_file() {
            *total_files += 1;
            if *total_files > MAX_COW_COPY_FILES {
                return Err(format!(
                    "`--copy` aborted: directory exceeds {MAX_COW_COPY_FILES} files limit"
                ));
            }
            *total_bytes = total_bytes.saturating_add(meta.len());
            if *total_bytes > MAX_COW_COPY_BYTES {
                return Err(format!(
                    "`--copy` aborted: directory exceeds {} MiB limit",
                    MAX_COW_COPY_BYTES / (1024 * 1024)
                ));
            }
            // `std::fs::copy` automatically leverages APFS `fclonefileat` (CoW) on macOS and
            // `copy_file_range` on Linux when supported.
            fs::copy(&src_path, &dst_path)
                .map_err(|e| format!("failed copying `{}`: {e}", src_path.display()))?;
        } else if ft.is_symlink() {
            let _ = crate::platform::copy_or_symlink(&src_path, &dst_path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn git_worktree_isolates_subdir_auto_cleans_when_clean_and_preserves_when_dirty() {
        let base = std::env::temp_dir().join(format!(
            "ax-wt-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let repo = base.join("repo");
        let sub = repo.join("crates/app");
        fs::create_dir_all(&sub).unwrap();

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
        fs::write(sub.join("lib.rs"), "pub fn ok() {}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init", "--quiet"]);

        // Clean worktree: created in matching subdir, auto-cleaned on exit.
        let wt1_dir = base.join("wt1");
        let iso1 = create_git_worktree(&sub, &wt1_dir).unwrap();
        assert_eq!(iso1.worker_cwd(&sub), wt1_dir.join("crates/app"));
        assert!(wt1_dir.join("crates/app/lib.rs").is_file());
        assert_eq!(
            finalize_isolation(&iso1),
            IsolationExitStatus::WorktreeCleaned
        );
        assert!(!wt1_dir.exists());

        // Dirty worktree: preserved on exit with exact changed file count.
        let wt2_dir = base.join("wt2");
        let iso2 = create_git_worktree(&sub, &wt2_dir).unwrap();
        assert!(detect_git_branch(&wt2_dir).is_some());
        assert!(!detect_git_dirty(&wt2_dir, true));
        fs::write(wt2_dir.join("crates/app/lib.rs"), "pub fn edited() {}\n").unwrap();
        assert!(detect_git_dirty(&wt2_dir, false));
        assert!(detect_git_status(&wt2_dir).1);
        match finalize_isolation(&iso2) {
            IsolationExitStatus::WorktreePreserved {
                path,
                changed_files,
                commits_ahead,
            } => {
                assert_eq!(path, wt2_dir);
                assert_eq!(changed_files, 1);
                assert_eq!(commits_ahead, 0);
            }
            other => panic!("expected WorktreePreserved, got {other:?}"),
        }
        assert!(wt2_dir.is_dir());

        // Cleanup test dir cleanly via git worktree remove first.
        let _ = Command::new("git")
            .current_dir(&repo)
            .args([
                "worktree",
                "remove",
                "--force",
                &wt2_dir.display().to_string(),
            ])
            .status();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn non_git_directory_rejects_worktree_and_supports_cow_copy() {
        let base = std::env::temp_dir().join(format!(
            "ax-nogit-wt-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        let plain = base.join("plain");
        fs::create_dir_all(plain.join("target")).unwrap();
        fs::write(plain.join("hello.txt"), "world\n").unwrap();
        fs::write(plain.join("target/big.bin"), "ignored").unwrap();

        let err = create_git_worktree(&plain, &base.join("wt")).unwrap_err();
        assert!(err.contains("not inside a git repository"));
        assert!(err.contains("--copy"));

        let copy_dir = base.join("copy");
        let iso = create_cow_copy(&plain, &copy_dir, Path::new("/nonexistent-home")).unwrap();
        assert_eq!(
            fs::read_to_string(copy_dir.join("hello.txt")).unwrap(),
            "world\n"
        );
        assert!(!copy_dir.join("target").exists());
        assert_eq!(
            finalize_isolation(&iso),
            IsolationExitStatus::CopyPreserved {
                path: copy_dir.clone()
            }
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn managed_worktree_path_and_untracked_diff_handle_edge_cases() {
        assert!(is_managed_worktree_path(Path::new(
            "/Users/me/.local/share/anix/worktrees/sub-abcd1234"
        )));
        assert!(is_managed_worktree_path(Path::new(
            r"C:\Users\me\.local\share\anix\worktrees\sub-abcd1234\"
        )));
        assert!(!is_managed_worktree_path(Path::new(
            "/Users/me/.local/share/anix/worktrees/sub-abcd1234/nested"
        )));
        assert!(!is_managed_worktree_path(Path::new("/Users/me/proj")));

        let base = std::env::temp_dir().join(format!(
            "ax-synth-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        fs::create_dir_all(&base).unwrap();

        let empty = base.join("empty.txt");
        fs::write(&empty, b"").unwrap();
        assert!(synthesize_untracked_diff(&empty, "empty.txt", 200).contains("new file mode"));

        let bin = base.join("img.bin");
        fs::write(&bin, b"\x89PNG\x00\x01\x02").unwrap();
        assert!(synthesize_untracked_diff(&bin, "img.bin", 200).contains("Binary file (7 bytes)"));

        let long = base.join("long.txt");
        fs::write(&long, "a\nb\nc\nd\n").unwrap();
        let diff = synthesize_untracked_diff(&long, "long.txt", 2);
        assert!(diff.contains("+a\n+b\n"));
        assert!(diff.contains("+2 more lines omitted"));

        let _ = fs::remove_dir_all(&base);
    }
}
