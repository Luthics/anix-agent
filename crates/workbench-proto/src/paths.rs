//! Shared cross-platform executable & home directory lookup helpers.
//!
//! Single source of truth for locating `anix` (Layer 1) and `anix-agent` across
//! `workbench-core`, `anix-acp`, `anix-hive`, `anix-web`, and the root CLI.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Discover the user's home directory across Unix (`HOME`) and Windows
/// (`HOME` > `USERPROFILE` > `HOMEDRIVE` + `HOMEPATH`).
pub fn discover_home_dir() -> Option<PathBuf> {
    if let Some(v) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    #[cfg(windows)]
    {
        if let Some(v) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(v));
        }
        if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
            let mut combined = drive;
            combined.push(&path);
            if !combined.is_empty() {
                return Some(PathBuf::from(combined));
            }
        }
    }
    None
}

/// Resolve `${XDG_CONFIG_HOME:-~/.config}` (strict XDG across Unix & Windows).
pub fn xdg_config_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    discover_home_dir().map(|h| h.join(".config"))
}

/// Resolve `${XDG_STATE_HOME:-~/.local/state}` (strict XDG across Unix & Windows).
pub fn xdg_state_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    discover_home_dir().map(|h| h.join(".local").join("state"))
}

/// Resolve `${XDG_CACHE_HOME:-~/.cache}` (strict XDG across Unix & Windows).
pub fn xdg_cache_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    discover_home_dir().map(|h| h.join(".cache"))
}

/// Resolve `${XDG_DATA_HOME:-~/.local/share}` (strict XDG across Unix & Windows).
pub fn xdg_data_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    discover_home_dir().map(|h| h.join(".local").join("share"))
}

/// Resolve `${XDG_CONFIG_HOME:-~/.config}/anix-agent`.
pub fn anix_agent_config_dir() -> io::Result<PathBuf> {
    xdg_config_root()
        .map(|r| r.join("anix-agent"))
        .ok_or_else(|| io::Error::other("home directory environment variable is not set"))
}

/// Resolve `${XDG_STATE_HOME:-~/.local/state}/anix-agent`.
pub fn anix_agent_state_dir() -> io::Result<PathBuf> {
    xdg_state_root()
        .map(|r| r.join("anix-agent"))
        .ok_or_else(|| io::Error::other("home directory environment variable is not set"))
}

/// Resolve `${XDG_CACHE_HOME:-~/.cache}/anix-agent`.
pub fn anix_agent_cache_dir() -> io::Result<PathBuf> {
    xdg_cache_root()
        .map(|r| r.join("anix-agent"))
        .ok_or_else(|| io::Error::other("home directory environment variable is not set"))
}

/// Collapse CR/LF into spaces, trim, and truncate to `max_chars` scalar values with `'…'`.
pub fn truncate_single_line(raw: &str, max_chars: usize) -> String {
    let single = raw.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Atomically write `bytes` to `path` via a sibling `0600` temp file (`create_new` + `sync_all` +
/// `rename`), ensuring the parent directory exists (`0700` on Unix) and cleaning up on failure.
pub fn write_file_atomic_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_dir_0700(parent)?;
    }
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp.{}.{ts_ns:x}.{seq}",
        std::process::id()
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    if let Err(err) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    drop(f);

    #[cfg(windows)]
    let _ = fs::remove_file(path);
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Atomically deliver `bytes` into POSIX Maildir `<dir>/new/` (`tmp/` -> `0600` + `sync_data` ->
/// `rename`), returning the delivered filename.
pub fn deliver_maildir_bytes(dir: &Path, ext: &str, bytes: &[u8]) -> io::Result<String> {
    ensure_maildir(dir)?;
    let ts_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let clean_ext = ext.trim_start_matches('.');
    let filename = format!("{ts_ns:020}-{pid}-{seq:08x}.{clean_ext}");
    let tmp_path = dir.join("tmp").join(&filename);
    let new_path = dir.join("new").join(&filename);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp_path)?;
    if let Err(err) = f.write_all(bytes).and_then(|()| f.sync_data()) {
        drop(f);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(f);

    fs::rename(&tmp_path, &new_path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })?;
    Ok(filename)
}

/// Return sorted non-hidden regular filenames currently waiting in `<dir>/new/`.
pub fn list_maildir_new(dir: &Path) -> io::Result<Vec<String>> {
    let new_dir = dir.join("new");
    if !new_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = fs::read_dir(&new_dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if path.is_file() {
                e.file_name()
                    .into_string()
                    .ok()
                    .filter(|name| !name.starts_with('.'))
            } else {
                None
            }
        })
        .collect();
    names.sort();
    Ok(names)
}

/// Atomically claim `<dir>/new/<filename>` into `<dir>/cur/<filename>` and read its UTF-8 text.
/// Returns `None` if another reader won the rename race or the file is unreadable (quarantining
/// corrupt/non-UTF-8 files into `<dir>/done/`).
pub fn claim_maildir_file(dir: &Path, filename: &str) -> Option<String> {
    let src = dir.join("new").join(filename);
    let dst = dir.join("cur").join(filename);
    if fs::rename(&src, &dst).is_err() {
        return None;
    }
    match fs::read_to_string(&dst) {
        Ok(raw) => Some(raw),
        Err(_) => {
            let _ = fs::rename(&dst, dir.join("done").join(filename));
            None
        }
    }
}

/// Create a new named-branch Git worktree (`git worktree add -b <branch> <dest> HEAD`)
/// anchored to the repository containing `base_cwd`, returning the canonical repository root.
pub fn create_named_git_worktree(
    base_cwd: &Path,
    dest: &Path,
    branch: &str,
) -> Result<PathBuf, String> {
    use std::process::{Command, Stdio};

    let top = Command::new("git")
        .arg("-C")
        .arg(base_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed checking git repository: {e}"))?;
    if !top.status.success() {
        return Err(
            "`workspace: worktree` requires a git repository (use `direct` for non-git directories)"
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

/// Strip Windows extended-length verbatim prefixes (`\\?\C:\...` -> `C:\...`, `\\?\UNC\srv\sh` -> `\\srv\sh`).
pub fn strip_windows_verbatim_prefix(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return std::borrow::Cow::Owned(format!(r"\\{unc}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return std::borrow::Cow::Borrowed(rest);
        }
    }
    std::borrow::Cow::Borrowed(raw)
}

/// Return `true` when `path` points to an existing executable file.
pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
    }
}

/// Resolve an executable candidate at `base`, checking `PATHEXT` extensions on Windows
/// (`.com`, `.exe`, `.bat`, `.cmd`) before falling back to an extensionless file.
///
/// Checking `PATHEXT` first on Windows is critical for npm/bun global shims (e.g. `codex-acp`
/// alongside `codex-acp.cmd`): the extensionless file is a POSIX `#!/bin/sh` script that
/// Windows `CreateProcessW` cannot execute, whereas `codex-acp.cmd` is the runnable shim.
pub fn resolve_exe_candidate(base: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if base.extension().is_none() {
            let exts = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
            for raw_ext in exts.split(';') {
                let ext = raw_ext.trim().trim_start_matches('.');
                if ext.is_empty() {
                    continue;
                }
                let mut cand = base.as_os_str().to_os_string();
                cand.push(".");
                cand.push(ext.to_ascii_lowercase());
                let p = PathBuf::from(cand);
                if is_executable_file(&p) {
                    return Some(p);
                }
            }
        }
    }
    if is_executable_file(base) {
        return Some(base.to_path_buf());
    }
    None
}

/// Locate `command` as an explicit path (if it contains a path separator) or on `$PATH`.
pub fn resolve_command_on_path(command: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(command);
    if direct.components().count() > 1 {
        return resolve_exe_candidate(&direct);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if let Some(found) = resolve_exe_candidate(&dir.join(command)) {
            return Some(found);
        }
    }
    None
}

/// Resolve the Layer 1 `anix` executable path:
/// `--anix-bin` > `$ANIX_BIN` > `$PATH` > `~/.local/bin/anix` > `current_exe().parent()/anix`.
pub fn resolve_anix_bin(explicit: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(p) = explicit {
        if let Some(found) = resolve_exe_candidate(p) {
            return Ok(found);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("explicit --anix-bin `{}` is not executable", p.display()),
        ));
    }
    if let Ok(env_p) = env::var("ANIX_BIN")
        && !env_p.trim().is_empty()
    {
        let p = PathBuf::from(env_p.trim());
        if let Some(found) = resolve_exe_candidate(&p) {
            return Ok(found);
        }
    }
    if let Some(found) = resolve_command_on_path("anix") {
        return Ok(found);
    }
    if let Some(home) = discover_home_dir()
        && let Some(found) = resolve_exe_candidate(&home.join(".local").join("bin").join("anix"))
    {
        return Ok(found);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
        && let Some(found) = resolve_exe_candidate(&dir.join("anix"))
    {
        return Ok(found);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Layer 1 `anix` binary not found in $PATH or ~/.local/bin/anix (install from https://github.com/Luthics/anix or pass --anix-bin)",
    ))
}

/// Resolve the `anix-agent` executable (`current_exe` > `$PATH` > `~/.local/bin/anix-agent`).
pub fn resolve_anix_agent_bin() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe()
        && exe.is_file()
    {
        return Some(exe);
    }
    if let Some(found) = resolve_command_on_path("anix-agent") {
        return Some(found);
    }
    if let Some(home) = discover_home_dir()
        && let Some(found) =
            resolve_exe_candidate(&home.join(".local").join("bin").join("anix-agent"))
    {
        return Some(found);
    }
    None
}

/// Create `dir` (and parents) and restrict permissions to `0700` on Unix.
pub fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Ensure `<dir>` and `{tmp,new,cur,done}` Maildir subdirectories exist (`0700` on Unix).
pub fn ensure_maildir(dir: &Path) -> io::Result<()> {
    ensure_dir_0700(dir)?;
    for sub in ["tmp", "new", "cur", "done"] {
        ensure_dir_0700(&dir.join(sub))?;
    }
    Ok(())
}

/// Expand leading `~` / `~/` against `home_dir`.
pub fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    if raw == "~" {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir.join(rest);
    }
    PathBuf::from(raw)
}

/// POSIX single-quote a shell argument when it contains characters outside a safe unquoted subset.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Decode a `file://` URI into a filesystem path (normalizing `file:///C:/...` on Windows).
pub fn decode_file_uri(uri: &str) -> Option<String> {
    let rest = uri.trim().strip_prefix("file://")?;
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let mut s = String::from_utf8(decoded).ok()?;
    if s.len() >= 3
        && s.as_bytes()[0] == b'/'
        && s.as_bytes()[1].is_ascii_alphabetic()
        && s.as_bytes()[2] == b':'
    {
        s.remove(0);
    }
    (!s.is_empty()).then_some(s)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strip leading YAML frontmatter (`---\n...\n---\n`) from a Markdown prompt/command file.
pub fn strip_frontmatter(raw: &str) -> &str {
    let trimmed = raw.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
        && let Some(idx) = rest.find("\n---")
    {
        let after = &rest[idx + 4..];
        return after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
    }
    trimmed
}

/// Build a sorted flat relative file list for `@` fuzzy file completion.
/// Prefers `git ls-files` and falls back to a bounded DFS walk outside git repos.
pub fn scan_workspace_files(cwd: &Path) -> Vec<String> {
    if let Ok(out) = std::process::Command::new("git")
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .current_dir(cwd)
        .output()
        && out.status.success()
    {
        let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(4000)
            .map(ToOwned::to_owned)
            .collect();
        if !files.is_empty() {
            files.sort();
            files.dedup();
            return files;
        }
    }
    let mut out = Vec::new();
    walk_workspace_dir(cwd, cwd, 0, &mut out);
    out.sort();
    out
}

fn walk_workspace_dir(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 6 || out.len() >= 2000 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 2000 {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.')
            || matches!(
                name.as_str(),
                "target" | "node_modules" | "dist" | "build" | "__pycache__" | "venv"
            )
        {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            walk_workspace_dir(root, &path, depth + 1, out);
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel_s = rel.display().to_string();
            out.push(if cfg!(windows) {
                rel_s.replace('\\', "/")
            } else {
                rel_s
            });
        }
    }
}

/// Decode raw child-process stdout/stderr bytes into UTF-8 text.
///
/// Uses a zero-copy UTF-8 fast path; on Windows, non-UTF-8 lines emitted by legacy OEM/ANSI
/// console tools (`cmd.exe`, `ping`, `ipconfig`, PowerShell 5.1 parse errors on CP936/CP932/CP949)
/// are decoded line-by-line via Win32 `MultiByteToWideChar` (`CP_OEMCP` -> `CP_ACP`) instead of
/// replacing every CJK character with U+FFFD.
pub fn decode_process_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    #[cfg(windows)]
    {
        decode_windows_process_output(bytes)
    }
    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Prepend UTF-8 console/pipe encoding setup for PowerShell `-Command` invocations so Windows
/// PowerShell 5.1 does not emit CP936/OEM bytes or ASCII-mangle piped UTF-8 output.
pub fn wrap_powershell_utf8_command(cmd_str: &str) -> String {
    format!(
        "[Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new($false)\r\n\
         $ProgressPreference = 'SilentlyContinue'\r\n\
         {cmd_str}"
    )
}

#[cfg(windows)]
fn decode_windows_codepage(bytes: &[u8], codepage: u32, flags: u32) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    // SAFETY: `bytes` is a valid non-empty slice of `len` bytes; passing null/0 queries required UTF-16 length.
    let needed = unsafe {
        MultiByteToWideChar(
            codepage,
            flags,
            bytes.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `wide` has length `needed` UTF-16 code units as queried above.
    let written = unsafe {
        MultiByteToWideChar(
            codepage,
            flags,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    Some(String::from_utf16_lossy(&wide))
}

#[cfg(windows)]
fn decode_windows_process_output(bytes: &[u8]) -> String {
    const CP_ACP: u32 = 0;
    const CP_OEMCP: u32 = 1;
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;

    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.split_inclusive(|&b| b == b'\n') {
        if let Ok(s) = std::str::from_utf8(chunk) {
            out.push_str(s);
        } else if let Some(s) = decode_windows_codepage(chunk, CP_OEMCP, MB_ERR_INVALID_CHARS)
            .or_else(|| decode_windows_codepage(chunk, CP_ACP, MB_ERR_INVALID_CHARS))
            .or_else(|| decode_windows_codepage(chunk, CP_OEMCP, 0))
        {
            out.push_str(&s);
        } else {
            out.push_str(&String::from_utf8_lossy(chunk));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_file_uri_handles_unix_windows_percent_and_invalid() {
        assert_eq!(
            decode_file_uri("file:///Users/me/my%20doc%231.md").as_deref(),
            Some("/Users/me/my doc#1.md")
        );
        assert_eq!(
            decode_file_uri("file://localhost/tmp/a%2Fb.txt").as_deref(),
            Some("/tmp/a/b.txt")
        );
        assert_eq!(
            decode_file_uri("file:///C:/Users/dev/file.rs").as_deref(),
            Some("C:/Users/dev/file.rs")
        );
        // Literal invalid percent sequence is preserved verbatim rather than panicking.
        assert_eq!(
            decode_file_uri("file:///tmp/100%done.txt").as_deref(),
            Some("/tmp/100%done.txt")
        );
        assert_eq!(decode_file_uri("https://example.com/a.png"), None);
        assert_eq!(decode_file_uri("file://"), None);
    }

    #[test]
    fn shell_quote_quotes_unsafe_and_escapes_single_quotes() {
        assert_eq!(shell_quote("simple/path-1.txt"), "simple/path-1.txt");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("hello world"), "'hello world'");
        assert_eq!(shell_quote("it's ok"), "'it'\\''s ok'");
        assert_eq!(shell_quote("a=b"), "'a=b'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn expand_tilde_and_strip_frontmatter_handle_edge_cases() {
        let home = Path::new("/home/alice");
        assert_eq!(expand_tilde("~", home), PathBuf::from("/home/alice"));
        assert_eq!(
            expand_tilde("~/proj/src", home),
            PathBuf::from("/home/alice/proj/src")
        );
        assert_eq!(expand_tilde("~bob/dir", home), PathBuf::from("~bob/dir"));
        assert_eq!(expand_tilde("/abs/path", home), PathBuf::from("/abs/path"));

        assert_eq!(
            strip_frontmatter("\u{feff}---\ntitle: Test\n---\nbody\n"),
            "body\n"
        );
        assert_eq!(
            strip_frontmatter("---\r\ntitle: Win\r\n---\r\nline1"),
            "line1"
        );
        assert_eq!(strip_frontmatter("plain markdown"), "plain markdown");
    }

    #[test]
    fn truncate_single_line_handles_cjk_and_newlines() {
        assert_eq!(
            truncate_single_line("  hello\r\nworld  ", 20),
            "hello  world"
        );
        assert_eq!(truncate_single_line("你好世界测试", 4), "你好世界…");
        assert_eq!(truncate_single_line("short", 5), "short");
    }

    #[test]
    fn atomic_write_and_maildir_delivery_are_private_and_lossless() {
        let base = env::temp_dir().join(format!("ax-proto-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let target = base.join("nested/secret.json");
        write_file_atomic_0600(&target, b"{\"k\":\"v\"}").expect("atomic write");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"k\":\"v\"}");
        // Overwrite existing file cleanly.
        write_file_atomic_0600(&target, b"{\"k\":\"v2\"}").expect("atomic overwrite");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"k\":\"v2\"}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let maildir = base.join("inbox");
        let name = deliver_maildir_bytes(&maildir, "msg", b"From: test\n\nhello")
            .expect("deliver maildir");
        assert!(name.ends_with(".msg"));
        assert!(maildir.join("new").join(&name).is_file());
        assert_eq!(
            fs::read_to_string(maildir.join("new").join(&name)).unwrap(),
            "From: test\n\nhello"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn walk_workspace_dir_skips_ignored_dirs_and_respects_depth() {
        let base = env::temp_dir().join(format!("ax-proto-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(base.join(".git")).unwrap();
        fs::create_dir_all(base.join("target/debug")).unwrap();
        fs::write(base.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(base.join("node_modules/pkg/index.js"), "").unwrap();
        fs::write(base.join(".git/HEAD"), "").unwrap();
        fs::write(base.join("target/debug/bin"), "").unwrap();

        let mut files = Vec::new();
        walk_workspace_dir(&base, &base, 0, &mut files);
        assert_eq!(files, vec!["src/main.rs".to_owned()]);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn process_output_and_powershell_utf8_wrapper_handle_unicode() {
        assert_eq!(
            decode_process_output("中文测试 123\r\n".as_bytes()),
            "中文测试 123\r\n"
        );
        let wrapped = wrap_powershell_utf8_command("Write-Output '你好'");
        assert!(wrapped.contains("[Console]::OutputEncoding"));
        assert!(wrapped.contains("UTF8Encoding"));
        assert!(wrapped.ends_with("\r\nWrite-Output '你好'"));
    }
}
