//! Fleet Push Upgrade engine: bounded release cache on the admin node, chunked staging &
//! independent SHA-256 verification on target nodes, and atomic self-upgrade over Hive
//! (APQT/1 direct or Blind-E2E `anixr://` Relay) with zero target GitHub access required.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_AGENT_REPO: &str = "Luthics/anix-agent";
/// 384 KiB raw chunks stay < 520 KiB as base64 JSON and < 960 KiB even after Blind-E2E Relay sealing.
pub const FLEET_CHUNK_BYTES: usize = 384 * 1024;
pub const MAX_ARCHIVE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CACHED_TAGS: usize = 3;
const MAX_STAGED_AGE_SECS: u64 = 600;
const LATEST_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedReleaseAsset {
    pub tag: String,
    pub target: String,
    pub filename: String,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedChunkResult {
    pub ok: bool,
    pub upload_id: String,
    pub written_bytes: usize,
    pub offset: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyUpgradeResult {
    pub ok: bool,
    pub prev_version: String,
    pub installed_path: String,
    pub sha256: String,
    pub restart_scheduled: bool,
}

/// Detect this node's release target triple (matches `.github/workflows/release.yml` & `src/update.rs`).
pub fn detect_current_target() -> &'static str {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-musl"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(
        target_os = "windows",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        "x86_64-pc-windows-gnu"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "aarch64-pc-windows-msvc"
    } else {
        "unknown"
    }
}

/// Best-effort target triple inference from topology `os` + `arch` labels (fallback when a
/// peer is running a pre-fleet version or offline).
pub fn infer_target_from_os_arch(os: &str, arch: &str) -> Option<&'static str> {
    let os_l = os.trim().to_ascii_lowercase();
    let arch_l = arch.trim().to_ascii_lowercase();
    match (os_l.as_str(), arch_l.as_str()) {
        ("linux", "x86_64" | "amd64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64" | "arm64") => Some("aarch64-unknown-linux-musl"),
        ("macos" | "darwin", "aarch64" | "arm64") => Some("aarch64-apple-darwin"),
        ("macos" | "darwin", "x86_64" | "amd64") => Some("x86_64-apple-darwin"),
        ("windows", "x86_64" | "amd64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64" | "arm64") => Some("aarch64-pc-windows-msvc"),
        _ => None,
    }
}

/// Resolve installation prefix (`ANIX_PREFIX` -> parent of `.../bin/anix-agent` -> `~/.local`).
pub fn resolve_install_prefix() -> Result<PathBuf, String> {
    if let Ok(env_prefix) = std::env::var("ANIX_PREFIX") {
        let trimmed = env_prefix.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let canon = workbench_core::platform::canonicalize_display(&exe);
        if let Some(bin_dir) = canon.parent()
            && bin_dir.file_name().and_then(|n| n.to_str()) == Some("bin")
            && let Some(prefix) = bin_dir.parent()
        {
            return Ok(prefix.to_path_buf());
        }
    }
    let home = workbench_proto::discover_home_dir()
        .ok_or_else(|| "home directory is not set".to_owned())?;
    Ok(home.join(".local"))
}

pub fn normalize_release_tag(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("invalid release tag".to_owned());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || trimmed.contains("..")
    {
        return Err(format!("unsafe release tag `{trimmed}`"));
    }
    if trimmed.starts_with('v') {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("v{trimmed}"))
    }
}

fn validate_target_triple(target: &str) -> Result<&str, String> {
    let t = target.trim();
    if t.is_empty()
        || t.len() > 64
        || !t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(format!("invalid target triple `{t}`"));
    }
    Ok(t)
}

fn validate_upload_id(id: &str) -> Result<&str, String> {
    let s = id.trim();
    if s.len() < 4
        || s.len() > 64
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(format!("invalid upload_id `{s}`"));
    }
    Ok(s)
}

fn validate_archive_filename(filename: &str) -> Result<&str, String> {
    let s = filename.trim();
    if s.is_empty()
        || s.len() > 128
        || s.contains('/')
        || s.contains('\\')
        || s.contains("..")
        || !s.ends_with(".tar.gz")
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(format!("invalid archive filename `{s}`"));
    }
    Ok(s)
}

pub fn release_cache_root() -> PathBuf {
    workbench_proto::xdg_cache_root()
        .unwrap_or_else(std::env::temp_dir)
        .join("anix-agent")
        .join("releases")
}

pub fn list_cached_tags() -> Vec<String> {
    let root = release_cache_root();
    let Ok(rd) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut tags: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    tags.sort();
    tags.reverse();
    tags
}

fn prune_release_cache_in(root: &Path, max_tags: usize) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (mtime, e.path())
        })
        .collect();
    if dirs.len() <= max_tags {
        return;
    }
    // Sort newest first; delete anything beyond `max_tags`.
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_dir) in dirs.into_iter().skip(max_tags) {
        let _ = fs::remove_dir_all(old_dir);
    }
}

fn latest_tag_cache() -> &'static Mutex<Option<(Instant, String)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Non-blocking read of the recently resolved GitHub latest tag (within TTL), if cached.
pub fn cached_latest_github_tag() -> Option<String> {
    latest_tag_cache().lock().ok().and_then(|g| {
        g.as_ref()
            .filter(|(at, _)| at.elapsed() < LATEST_CACHE_TTL)
            .map(|(_, t)| t.clone())
    })
}

/// Return `GITHUB_TOKEN` or `GH_TOKEN` if set and non-empty.
pub fn github_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Extract a `v*` release tag from a GitHub `/releases/tag/vX.Y.Z` redirect URL.
pub fn extract_tag_from_redirect_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed.rsplit('/').next()?;
    if last.starts_with('v') && last.len() > 1 {
        Some(last.to_owned())
    } else {
        None
    }
}

/// Extract a `.tar.gz` archive into `dest_dir` using system `tar`.
pub fn extract_tar_gz(archive: &Path, dest_dir: &Path) -> Result<(), String> {
    let out = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(dest_dir)
        .output()
        .map_err(|e| format!("failed invoking `tar`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("tar extraction failed for {}", archive.display())
        } else {
            format!("tar extraction failed: {detail}")
        });
    }
    Ok(())
}

pub fn resolve_latest_github_tag(repo: &str, force_refresh: bool) -> Result<String, String> {
    if !force_refresh
        && let Ok(guard) = latest_tag_cache().lock()
        && let Some((at, ref tag)) = *guard
        && at.elapsed() < LATEST_CACHE_TTL
    {
        return Ok(tag.clone());
    }

    let url = format!("https://github.com/{repo}/releases/latest");
    let mut resolved: Option<String> = None;

    // 1. Fast public redirect lookup (avoids GitHub REST API rate limits).
    if let Ok(out) = Command::new("curl")
        .args([
            "-fsSIL",
            "--max-time",
            "12",
            "-o",
            workbench_core::platform::null_device(),
            "-w",
            "%{url_effective}",
            &url,
        ])
        .output()
        && out.status.success()
        && let Some(tag) = extract_tag_from_redirect_url(&String::from_utf8_lossy(&out.stdout))
    {
        resolved = normalize_release_tag(&tag).ok();
    }

    // 2. Private repo / token fallback via GitHub REST API.
    if resolved.is_none()
        && let Some(tok) = github_token()
    {
        let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
        if let Ok(out) = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                "12",
                "-H",
                &format!("Authorization: Bearer {tok}"),
                "-H",
                "Accept: application/vnd.github+json",
                &api_url,
            ])
            .output()
            && out.status.success()
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
            && let Some(tag) = val.get("tag_name").and_then(serde_json::Value::as_str)
            && tag.starts_with('v')
        {
            resolved = normalize_release_tag(tag).ok();
        }
    }

    // 3. Authenticated `gh` CLI fallback.
    if resolved.is_none()
        && let Ok(out) = Command::new("gh")
            .args([
                "api",
                &format!("repos/{repo}/releases/latest"),
                "--jq",
                ".tag_name",
            ])
            .output()
        && out.status.success()
    {
        let tag_raw = String::from_utf8_lossy(&out.stdout);
        if !tag_raw.trim().is_empty() {
            resolved = normalize_release_tag(tag_raw.trim()).ok();
        }
    }

    let tag = resolved.ok_or_else(|| {
        format!(
            "failed to resolve latest release tag for `{repo}` (ensure network/curl works, or log in with `gh auth login` / set GITHUB_TOKEN)"
        )
    })?;
    if let Ok(mut guard) = latest_tag_cache().lock() {
        *guard = Some((Instant::now(), tag.clone()));
    }
    Ok(tag)
}

pub fn parse_sha256sums(sums_text: &str, filename: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hash), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let clean = name.trim_start_matches('*').trim_start_matches("./");
        if clean == filename {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|e| format!("failed to open `{}`: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed reading `{}`: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn download_url_to_file(url: &str, dest: &Path) -> Result<(), String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "--max-time", "120", "-o"])
        .arg(dest)
        .arg(url)
        .output()
        .map_err(|e| format!("failed invoking `curl`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("download `{url}` failed: {}", stderr.trim()));
    }
    Ok(())
}

/// Download (or reuse cached) release archive + `SHA256SUMS.txt` on the admin node, strictly
/// verifying SHA-256 and pruning cache to at most `MAX_CACHED_TAGS` tags.
pub fn ensure_cached_release_asset(
    repo: &str,
    raw_tag: &str,
    raw_target: &str,
) -> Result<CachedReleaseAsset, String> {
    let tag = normalize_release_tag(raw_tag)?;
    let target = validate_target_triple(raw_target)?;
    let filename = format!("anix-agent-{tag}-{target}.tar.gz");
    let cache_root = release_cache_root();
    let tag_dir = cache_root.join(&tag);
    fs::create_dir_all(&tag_dir)
        .map_err(|e| format!("failed creating cache dir `{}`: {e}", tag_dir.display()))?;

    let archive_path = tag_dir.join(&filename);
    let sums_path = tag_dir.join("SHA256SUMS.txt");

    // Fast path: cache hit with verified SHA-256.
    if archive_path.is_file()
        && sums_path.is_file()
        && let Ok(sums_text) = fs::read_to_string(&sums_path)
        && let Some(expected) = parse_sha256sums(&sums_text, &filename)
        && let Ok(actual) = compute_file_sha256(&archive_path)
        && actual == expected
    {
        let bytes = fs::metadata(&archive_path).map(|m| m.len()).unwrap_or(0);
        return Ok(CachedReleaseAsset {
            tag,
            target: target.to_owned(),
            filename,
            path: archive_path,
            sha256: actual,
            bytes,
        });
    }

    let tmp_dir = tag_dir.join(format!(".dl-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("failed creating temp download dir: {e}"))?;
    let tmp_archive = tmp_dir.join(&filename);
    let tmp_sums = tmp_dir.join("SHA256SUMS.txt");

    let dl_res = (|| -> Result<String, String> {
        // Try `gh release download` first (supports private/enterprise GitHub), then `curl`.
        let gh_ok = Command::new("gh")
            .args([
                "release",
                "download",
                &tag,
                "-R",
                repo,
                "-p",
                &filename,
                "-p",
                "SHA256SUMS.txt",
                "-D",
            ])
            .arg(&tmp_dir)
            .output()
            .is_ok_and(|o| o.status.success() && tmp_archive.is_file() && tmp_sums.is_file());

        if !gh_ok {
            let base = format!("https://github.com/{repo}/releases/download/{tag}");
            download_url_to_file(&format!("{base}/SHA256SUMS.txt"), &tmp_sums)?;
            download_url_to_file(&format!("{base}/{filename}"), &tmp_archive)?;
        }

        let sums_text = fs::read_to_string(&tmp_sums)
            .map_err(|e| format!("failed reading SHA256SUMS.txt: {e}"))?;
        let expected = parse_sha256sums(&sums_text, &filename)
            .ok_or_else(|| format!("checksum for `{filename}` missing in SHA256SUMS.txt"))?;
        let actual = compute_file_sha256(&tmp_archive)?;
        if actual != expected {
            return Err(format!(
                "SHA-256 mismatch for `{filename}` (expected {expected}, got {actual})"
            ));
        }
        fs::rename(&tmp_sums, &sums_path)
            .map_err(|e| format!("failed caching SHA256SUMS.txt: {e}"))?;
        fs::rename(&tmp_archive, &archive_path)
            .map_err(|e| format!("failed caching `{filename}`: {e}"))?;
        Ok(actual)
    })();

    let _ = fs::remove_dir_all(&tmp_dir);
    let sha256 = dl_res?;
    prune_release_cache_in(&cache_root, MAX_CACHED_TAGS);
    let bytes = fs::metadata(&archive_path).map(|m| m.len()).unwrap_or(0);
    Ok(CachedReleaseAsset {
        tag,
        target: target.to_owned(),
        filename,
        path: archive_path,
        sha256,
        bytes,
    })
}

fn staging_root() -> PathBuf {
    std::env::temp_dir().join("anix-fleet-stage")
}

fn cleanup_stale_staging(root: &Path) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let p = entry.path();
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age > MAX_STAGED_AGE_SECS {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

/// Receive one base64-encoded chunk on a target node into its bounded staging directory.
pub fn stage_upload_chunk(
    upload_id: &str,
    filename: &str,
    offset: u64,
    total_bytes: u64,
    data_b64: &str,
) -> Result<StagedChunkResult, String> {
    let uid = validate_upload_id(upload_id)?;
    let fname = validate_archive_filename(filename)?;
    if total_bytes == 0 || total_bytes > MAX_ARCHIVE_BYTES {
        return Err(format!(
            "total_bytes ({total_bytes}) out of allowed range (1..={MAX_ARCHIVE_BYTES})"
        ));
    }
    let decoded = B64
        .decode(data_b64.trim())
        .map_err(|e| format!("invalid base64 chunk: {e}"))?;
    let end = offset
        .checked_add(decoded.len() as u64)
        .ok_or_else(|| "chunk offset overflow".to_owned())?;
    if end > total_bytes {
        return Err(format!(
            "chunk end ({end}) exceeds total_bytes ({total_bytes})"
        ));
    }

    let root = staging_root();
    fs::create_dir_all(&root).map_err(|e| format!("failed creating stage dir: {e}"))?;
    cleanup_stale_staging(&root);

    let dir = root.join(uid);
    fs::create_dir_all(&dir).map_err(|e| format!("failed creating upload dir: {e}"))?;
    let path = dir.join(fname);
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("failed opening staged file: {e}"))?;
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("failed seeking staged file: {e}"))?;
    f.write_all(&decoded)
        .map_err(|e| format!("failed writing staged chunk: {e}"))?;

    Ok(StagedChunkResult {
        ok: true,
        upload_id: uid.to_owned(),
        written_bytes: decoded.len(),
        offset,
        total_bytes,
    })
}

fn find_agent_binary_in_extracted(extract_dir: &Path) -> Option<PathBuf> {
    let bin_name = format!("anix-agent{}", std::env::consts::EXE_SUFFIX);
    let direct = extract_dir.join("bin").join(&bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    let Ok(rd) = fs::read_dir(extract_dir) else {
        return None;
    };
    for entry in rd.flatten() {
        let candidate = entry.path().join("bin").join(&bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Independently verify SHA-256 of a `.tar.gz` archive, extract it, and atomically replace
/// `<prefix>/bin/anix-agent[.exe]`.
pub fn verify_and_install_archive(
    archive_path: &Path,
    expected_sha256: &str,
    prefix_override: Option<&Path>,
) -> Result<(PathBuf, String), String> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("expected_sha256 must be a 64-char hex digest".to_owned());
    }
    let actual = compute_file_sha256(archive_path)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 verification failed on target (expected {expected}, got {actual})"
        ));
    }

    let extract_dir = std::env::temp_dir().join(format!(
        "anix-fleet-extract-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("failed creating extract temp dir: {e}"))?;

    let install_res = (|| -> Result<PathBuf, String> {
        extract_tar_gz(archive_path, &extract_dir)?;
        let src_bin = find_agent_binary_in_extracted(&extract_dir)
            .ok_or_else(|| "archive missing `bin/anix-agent` binary".to_owned())?;
        let prefix = match prefix_override {
            Some(p) => p.to_path_buf(),
            None => resolve_install_prefix()?,
        };
        let dst_bin = prefix
            .join("bin")
            .join(format!("anix-agent{}", std::env::consts::EXE_SUFFIX));
        workbench_core::platform::atomic_install_exec(&src_bin, &dst_bin)?;
        Ok(dst_bin)
    })();

    let _ = fs::remove_dir_all(&extract_dir);
    install_res.map(|dst| (dst, actual))
}

/// Apply a staged chunked upload on this target node (always cleans up staging dir afterwards).
pub fn apply_staged_upgrade(
    upload_id: &str,
    filename: &str,
    expected_sha256: &str,
    prefix_override: Option<&Path>,
    restart_daemon: bool,
    restart_web: bool,
) -> Result<ApplyUpgradeResult, String> {
    let uid = validate_upload_id(upload_id)?;
    let fname = validate_archive_filename(filename)?;
    let stage_dir = staging_root().join(uid);
    let archive_path = stage_dir.join(fname);
    if !archive_path.is_file() {
        return Err(format!("staged archive `{fname}` not found for `{uid}`"));
    }

    let res = verify_and_install_archive(&archive_path, expected_sha256, prefix_override);
    let _ = fs::remove_dir_all(&stage_dir);

    let (installed_path, sha256) = res?;
    let restart_scheduled = if restart_daemon || restart_web {
        schedule_delayed_restart(installed_path.clone(), restart_daemon, restart_web);
        true
    } else {
        false
    };

    Ok(ApplyUpgradeResult {
        ok: true,
        prev_version: workbench_proto::APP_VERSION.to_owned(),
        installed_path: installed_path.display().to_string(),
        sha256,
        restart_scheduled,
    })
}

/// Spawn a detached background restart 700ms after returning HTTP `200 OK` so the caller gets a
/// clean confirmation before the upgraded daemon/web process replaces itself.
pub fn schedule_delayed_restart(exe: PathBuf, restart_daemon: bool, restart_web: bool) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        if restart_web {
            spawn_detached_restart_helper(&exe, &["web", "restart"], "web");
            std::thread::sleep(Duration::from_millis(300));
        }
        if restart_daemon {
            spawn_detached_restart_helper(&exe, &["daemon", "restart"], "daemon");
        }
    });
}

fn spawn_detached_restart_helper(exe: &Path, args: &[&str], tag: &str) {
    // On Linux with `systemd --user`, `setsid()` leaves the child inside the dying unit's cgroup,
    // so systemd kills it mid-restart if the helper runs `stop` before `start`. Launching via a
    // transient `systemd-run --user --no-block` service moves the helper out of our cgroup while
    // failing fast (<10ms) inside containers or headless hosts without user D-Bus.
    #[cfg(target_os = "linux")]
    {
        let unit = format!("anix-agent-restart-{tag}-{}", std::process::id());
        let launched = Command::new("systemd-run")
            .args([
                "--user",
                "--unit",
                &unit,
                "--collect",
                "--quiet",
                "--no-block",
                "--",
            ])
            .arg(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success());
        if launched {
            return;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = tag;

    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_restart_cmd(&mut cmd);
    let _ = cmd.spawn();
}

fn detach_restart_cmd(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches the restarter from the dying daemon.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_stage_verifies_sha256_and_installs_atomically() {
        let tmp =
            std::env::temp_dir().join(format!("anix-fleet-test-{}", uuid::Uuid::new_v4().simple()));
        let src_stage = tmp.join("anix-agent-v0.0.99-test");
        let bin_name = format!("anix-agent{}", std::env::consts::EXE_SUFFIX);
        fs::create_dir_all(src_stage.join("bin")).unwrap();
        let fake_payload = b"#!/bin/sh\necho anix-agent-v0.0.99\n";
        fs::write(src_stage.join("bin").join(&bin_name), fake_payload).unwrap();

        let archive_name = "anix-agent-v0.0.99-test.tar.gz";
        let archive_path = tmp.join(archive_name);
        let tar_ok = Command::new("tar")
            .arg("-czf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&tmp)
            .arg("anix-agent-v0.0.99-test")
            .status()
            .expect("invoke tar");
        assert!(tar_ok.success());

        let raw = fs::read(&archive_path).unwrap();
        let sha = compute_file_sha256(&archive_path).unwrap();
        let upload_id = format!("up-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);

        // Split into 3 chunks and stage them.
        let chunk_sz = (raw.len() / 3).max(1);
        let mut offset = 0usize;
        while offset < raw.len() {
            let end = (offset + chunk_sz).min(raw.len());
            let b64 = B64.encode(&raw[offset..end]);
            let st = stage_upload_chunk(
                &upload_id,
                archive_name,
                offset as u64,
                raw.len() as u64,
                &b64,
            )
            .expect("stage chunk");
            assert!(st.ok);
            offset = end;
        }

        // Tampered SHA-256 must fail and clean up.
        let dest_prefix = tmp.join("install-prefix");
        let bad_sha = "0".repeat(64);
        let err = apply_staged_upgrade(
            &upload_id,
            archive_name,
            &bad_sha,
            Some(&dest_prefix),
            false,
            false,
        )
        .expect_err("tampered sha must fail");
        assert!(err.contains("SHA-256 verification failed"));
        assert!(!dest_prefix.join("bin").join(&bin_name).exists());

        // Re-stage and apply with real SHA-256 -> atomic install succeeds.
        let upload_id2 = format!("up2-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        stage_upload_chunk(
            &upload_id2,
            archive_name,
            0,
            raw.len() as u64,
            &B64.encode(&raw),
        )
        .expect("stage full");
        let res = apply_staged_upgrade(
            &upload_id2,
            archive_name,
            &sha,
            Some(&dest_prefix),
            false,
            false,
        )
        .expect("apply valid archive");
        assert!(res.ok);
        assert_eq!(res.sha256, sha);
        assert_eq!(
            fs::read(dest_prefix.join("bin").join(&bin_name)).unwrap(),
            fake_payload
        );
        assert!(!staging_root().join(&upload_id2).exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn release_cache_prunes_oldest_tags_beyond_limit() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-fleet-cache-prune-{}",
            uuid::Uuid::new_v4().simple()
        ));
        for tag in ["v0.0.10", "v0.0.11", "v0.0.12", "v0.0.13", "v0.0.14"] {
            let d = tmp.join(tag);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("marker"), tag).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        prune_release_cache_in(&tmp, 3);
        let remaining: Vec<String> = fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(remaining.len(), 3);
        let _ = fs::remove_dir_all(&tmp);
    }
}
