//! Self-updater for `anix-agent` (Layer 3–4 unified workbench) and the underlying `anix` runtime
//! (Layers 1–2) via GitHub Releases with mandatory SHA-256 verification and atomic binary replacement.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::Value;
use sha2::{Digest, Sha256};

const DEFAULT_AGENT_REPO: &str = "Luthics/anix-agent";
const DEFAULT_ANIX_REPO: &str = "Luthics/anix";

/// Options for `anix-agent update`.
#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub check: bool,
    pub version: Option<String>,
    pub anix_version: Option<String>,
    pub agent_only: bool,
    pub anix_only: bool,
    pub prefix: Option<PathBuf>,
    pub force: bool,
}

/// Entrypoint for the `anix-agent update` CLI subcommand.
pub fn run_update(opts: &UpdateOptions) -> ExitCode {
    match run_update_inner(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("anix-agent update: {err}");
            ExitCode::FAILURE
        }
    }
}

fn resolve_agent_repo() -> String {
    if let Ok(val) = std::env::var("ANIX_AGENT_REPO") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    DEFAULT_AGENT_REPO.to_owned()
}

fn run_update_inner(opts: &UpdateOptions) -> Result<(), String> {
    let target = detect_target()?;
    let prefix = resolve_prefix(opts.prefix.as_deref())?;
    let agent_repo = resolve_agent_repo();
    let anix_repo = std::env::var("ANIX_REPO").unwrap_or_else(|_| DEFAULT_ANIX_REPO.to_owned());

    let update_anix = !opts.agent_only;
    let update_agent = !opts.anix_only;

    println!("Target: {target}");
    println!("Prefix: {}", prefix.display());

    let mut any_updated = false;

    if update_anix {
        let current_anix = detect_installed_anix_version(&prefix);
        let target_tag = match opts.anix_version.as_deref() {
            Some(v) => normalize_tag(v),
            None => resolve_latest_tag(&anix_repo)?,
        };
        let current_label = current_anix
            .as_deref()
            .map(normalize_tag)
            .unwrap_or_else(|| "not installed".to_owned());

        let pinned = opts.anix_version.is_some();
        let up_to_date = !opts.force
            && current_anix.as_deref().is_some_and(|cur| {
                if pinned {
                    versions_match(cur, &target_tag)
                } else {
                    is_current_at_least(cur, &target_tag)
                }
            });

        if up_to_date {
            let note = if current_anix
                .as_deref()
                .is_some_and(|cur| versions_match(cur, &target_tag))
            {
                "up to date".to_owned()
            } else {
                format!("ahead of latest {target_tag}")
            };
            println!("anix:       {current_label} ({note})");
        } else if opts.check {
            println!("anix:       {current_label} -> {target_tag} (update available)");
        } else {
            println!("==> Updating anix: {current_label} -> {target_tag}");
            update_anix_release(&anix_repo, &target_tag, target, &prefix)?;
            let after = detect_installed_anix_version(&prefix)
                .map(|v| normalize_tag(&v))
                .unwrap_or_else(|| target_tag.clone());
            println!("✓ anix updated to {after}");
            any_updated = true;
        }
    }

    if update_agent {
        let current_agent = workbench_proto::APP_VERSION;
        let target_tag = match opts.version.as_deref() {
            Some(v) => normalize_tag(v),
            None => resolve_latest_tag(&agent_repo)?,
        };
        let current_label = normalize_tag(current_agent);
        let pinned = opts.version.is_some();
        let up_to_date = !opts.force
            && if pinned {
                versions_match(current_agent, &target_tag)
            } else {
                is_current_at_least(current_agent, &target_tag)
            };

        if up_to_date {
            let note = if versions_match(current_agent, &target_tag) {
                "up to date".to_owned()
            } else {
                format!("ahead of latest {target_tag}")
            };
            println!("anix-agent: {current_label} ({note})");
        } else if opts.check {
            println!("anix-agent: {current_label} -> {target_tag} (update available)");
        } else {
            println!("==> Updating anix-agent: {current_label} -> {target_tag}");
            update_agent_release(&agent_repo, &target_tag, target, &prefix)?;
            println!("✓ anix-agent updated to {target_tag}");
            post_update_service_check(&prefix, &target_tag);
            any_updated = true;
        }
    }

    if !opts.check && !any_updated {
        println!("Everything is already up to date.");
    }
    Ok(())
}

/// After replacing `anix-agent`, refresh any live proxy-mode WebUI gateway (stateless, zero impact
/// on running workers) and notify the user if the host daemon is still running an older binary.
fn post_update_service_check(prefix: &Path, target_tag: &str) {
    let default_sock = workbench_core::hostclient::HostClient::default_socket_path();
    let sock = anix_web::service::resolve_installed_web_socket(&default_sock);
    let new_exe = prefix.join("bin").join(if cfg!(windows) {
        "anix-agent.exe"
    } else {
        "anix-agent"
    });
    let web_live = anix_web::service::read_live_web_state(&sock).is_some();
    let web_installed = anix_web::service::web_service_info().installed;
    if (web_live || web_installed) && new_exe.is_file() {
        // Invoke `<new_exe> web restart` preserving the installed launcher's `--socket` and
        // existing bind/auth config without overriding `--bind`.
        let mut cmd = Command::new(&new_exe);
        cmd.args(["web", "restart"]);
        if sock != default_sock {
            cmd.arg("--socket").arg(&sock);
        }
        match cmd.status() {
            Ok(s) if s.success() => {}
            _ => {
                println!("  note: run `anix-agent web restart` to apply {target_tag} to WebUI");
            }
        }
    }
    if let Some(client) = workbench_core::hostclient::HostClient::try_connect(&sock) {
        let rx = client.subscribe();
        if let Ok(workbench_proto::HostFrame::Hello { version, .. }) =
            rx.recv_timeout(std::time::Duration::from_secs(2))
            && !versions_match(&version, target_tag)
        {
            println!(
                "  note: running host daemon is still v{version} — run `anix-agent daemon restart` when ready to switch to {target_tag}"
            );
        }
    }
}

pub fn detect_target() -> Result<&'static str, String> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok("x86_64-unknown-linux-musl")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Ok("aarch64-unknown-linux-musl")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Ok("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Ok("x86_64-apple-darwin")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Ok("x86_64-pc-windows-msvc")
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        Ok("aarch64-pc-windows-msvc")
    } else {
        Err(format!(
            "unsupported platform: {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ))
    }
}

fn resolve_prefix(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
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

fn resolve_config_dir() -> Result<PathBuf, String> {
    let root =
        workbench_proto::xdg_config_root().ok_or_else(|| "home directory is not set".to_owned())?;
    Ok(root.join("anix"))
}

pub fn normalize_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('v') {
        trimmed.to_owned()
    } else {
        format!("v{trimmed}")
    }
}

pub fn versions_match(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('v') == b.trim().trim_start_matches('v')
}

fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches('v');
    let base = clean.split('-').next()?;
    let mut parts = base.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_current_at_least(current: &str, target: &str) -> bool {
    if versions_match(current, target) {
        return true;
    }
    match (parse_semver_triple(current), parse_semver_triple(target)) {
        (Some(c), Some(t)) => {
            if c != t {
                c > t
            } else {
                // Under SemVer, `0.0.6-dev.abc` is LESS than stable `0.0.6`.
                let c_pre = current.trim().trim_start_matches('v').contains('-');
                let t_pre = target.trim().trim_start_matches('v').contains('-');
                !c_pre || t_pre
            }
        }
        _ => false,
    }
}

pub fn parse_anix_version_output(stdout: &str) -> Option<String> {
    // Expected: `anix 0.0.10 (ir_version=1)`
    let line = stdout.lines().next()?.trim();
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    let ver = if first == "anix" {
        parts.next()?
    } else {
        first
    };
    let clean = ver.trim_start_matches('v');
    if clean.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        Some(clean.to_owned())
    } else {
        None
    }
}

fn detect_installed_anix_version(prefix: &Path) -> Option<String> {
    let candidate = prefix.join("bin").join("anix");
    let bin =
        crate::platform::resolve_exe_candidate(&candidate).unwrap_or_else(|| PathBuf::from("anix"));
    let out = Command::new(bin).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_anix_version_output(&text)
}

fn github_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub fn extract_tag_from_redirect_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed.rsplit('/').next()?;
    if last.starts_with('v') && last.len() > 1 {
        Some(last.to_owned())
    } else {
        None
    }
}

fn resolve_latest_tag(repo: &str) -> Result<String, String> {
    let url = format!("https://github.com/{repo}/releases/latest");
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
        return Ok(normalize_tag(&tag));
    }

    // 2. Private repo / token fallback via GitHub REST API.
    if let Some(tok) = github_token() {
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
            && let Ok(val) = serde_json::from_slice::<Value>(&out.stdout)
            && let Some(tag) = val.get("tag_name").and_then(Value::as_str)
            && tag.starts_with('v')
        {
            return Ok(normalize_tag(tag));
        }
    }

    // 3. Authenticated `gh` CLI fallback.
    if let Ok(out) = Command::new("gh")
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
            return Ok(normalize_tag(tag_raw.trim()));
        }
    }

    Err(format!(
        "failed to resolve latest release tag for `{repo}` (ensure network/curl works, or log in with `gh auth login` / set GITHUB_TOKEN)"
    ))
}

fn curl_download(url: &str, dest: &Path) -> bool {
    Command::new("curl")
        .args(["-fsSL", "--retry", "3", "--retry-delay", "1", "-o"])
        .arg(dest)
        .arg(url)
        .status()
        .is_ok_and(|s| s.success())
}

fn download_release_assets(
    repo: &str,
    tag: &str,
    archive_name: &str,
    dest_dir: &Path,
) -> Result<(), String> {
    let archive_dest = dest_dir.join(archive_name);
    let sums_dest = dest_dir.join("SHA256SUMS.txt");
    let base_url = format!("https://github.com/{repo}/releases/download/{tag}");

    // 1. Public direct download.
    if curl_download(&format!("{base_url}/{archive_name}"), &archive_dest)
        && curl_download(&format!("{base_url}/SHA256SUMS.txt"), &sums_dest)
    {
        return Ok(());
    }
    let _ = fs::remove_file(&archive_dest);
    let _ = fs::remove_file(&sums_dest);

    // 2. Authenticated `gh` CLI fallback (supports private repos).
    if Command::new("gh")
        .args([
            "release",
            "download",
            tag,
            "-R",
            repo,
            "-p",
            archive_name,
            "-p",
            "SHA256SUMS.txt",
            "-D",
        ])
        .arg(dest_dir)
        .arg("--clobber")
        .status()
        .is_ok_and(|s| s.success())
        && archive_dest.is_file()
        && sums_dest.is_file()
    {
        return Ok(());
    }

    // 3. GitHub REST API token fallback.
    if let Some(tok) = github_token() {
        let api_url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
        let out = Command::new("curl")
            .args([
                "-fsSL",
                "-H",
                &format!("Authorization: Bearer {tok}"),
                "-H",
                "Accept: application/vnd.github+json",
                &api_url,
            ])
            .output()
            .map_err(|e| format!("failed to invoke curl: {e}"))?;
        if out.status.success()
            && let Ok(rel) = serde_json::from_slice::<Value>(&out.stdout)
            && let Some(assets) = rel.get("assets").and_then(Value::as_array)
        {
            for (name, dest) in [
                (archive_name, &archive_dest),
                ("SHA256SUMS.txt", &sums_dest),
            ] {
                let asset_url = assets
                    .iter()
                    .find(|a| a.get("name").and_then(Value::as_str) == Some(name))
                    .and_then(|a| a.get("url").and_then(Value::as_str))
                    .ok_or_else(|| format!("asset `{name}` not found in {repo} release {tag}"))?;
                let ok = Command::new("curl")
                    .args([
                        "-fsSL",
                        "-H",
                        &format!("Authorization: Bearer {tok}"),
                        "-H",
                        "Accept: application/octet-stream",
                        "-o",
                    ])
                    .arg(dest)
                    .arg(asset_url)
                    .status()
                    .is_ok_and(|s| s.success());
                if !ok {
                    return Err(format!(
                        "failed to download asset `{name}` from {repo} release {tag}"
                    ));
                }
            }
            return Ok(());
        }
    }

    Err(format!(
        "failed to download `{archive_name}` and `SHA256SUMS.txt` from {repo} ({tag})"
    ))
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

fn compute_file_sha256(path: &Path) -> Result<String, String> {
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

pub fn verify_sha256(archive_path: &Path, sums_path: &Path) -> Result<(), String> {
    let filename = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid archive filename".to_owned())?;
    let sums_text = fs::read_to_string(sums_path)
        .map_err(|e| format!("failed to read {}: {e}", sums_path.display()))?;
    let expected = parse_sha256sums(&sums_text, filename)
        .ok_or_else(|| format!("checksum entry for `{filename}` not found in SHA256SUMS.txt"))?;
    let actual = compute_file_sha256(archive_path)?;

    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for `{filename}` (expected {expected}, got {actual})"
        ));
    }
    Ok(())
}

fn extract_tar_gz(archive: &Path, dest_dir: &Path) -> Result<(), String> {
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

/// Atomically installs an executable file via a sibling temp file + `rename` so replacing
/// a running binary never hits `ETXTBSY`.
fn atomic_install_exec(src: &Path, dst: &Path) -> Result<(), String> {
    crate::platform::atomic_install_exec(src, dst)
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn agent_release_stem(tag: &str, target: &str) -> String {
    format!("anix-agent-{tag}-{target}")
}

fn update_agent_release(repo: &str, tag: &str, target: &str, prefix: &Path) -> Result<(), String> {
    let tmp = TempDirGuard::new("anix-agent-update")?;
    let stem = agent_release_stem(tag, target);
    let archive_name = format!("{stem}.tar.gz");
    download_release_assets(repo, tag, &archive_name, tmp.path())?;
    verify_sha256(
        &tmp.path().join(&archive_name),
        &tmp.path().join("SHA256SUMS.txt"),
    )?;
    extract_tar_gz(&tmp.path().join(&archive_name), tmp.path())?;

    let stage = tmp.path().join(&stem);
    install_agent_from_stage(&stage, prefix)
}

fn exe_name(base: &str) -> String {
    format!("{base}{}", std::env::consts::EXE_SUFFIX)
}

const STARTER_ANIX_CONFIG: &str = r#"[defaults]
model = "openai-responses/deepseek-v4.1-flash"
shell = "msh"
max_turns = 100
max_tokens = 256000
compact_threshold = 0.8
output = "reply"
stderr = "auto"

[providers.openai-responses]
bin = "anix-provider"
args = ["openai-responses"]
mode = "coprocess"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
# api_key = "sk-..."   # Optional static key (api_key_env takes precedence when set)
timeout_sec = 120
"#;

fn install_agent_from_stage(stage: &Path, prefix: &Path) -> Result<(), String> {
    let agent_bin = exe_name("anix-agent");
    let agent_src = stage.join("bin").join(&agent_bin);
    if !agent_src.is_file() {
        return Err(format!(
            "unexpected archive layout: missing {}",
            agent_src.display()
        ));
    }
    atomic_install_exec(&agent_src, &prefix.join("bin").join(&agent_bin))
}

fn update_anix_release(repo: &str, tag: &str, target: &str, prefix: &Path) -> Result<(), String> {
    let tmp = TempDirGuard::new("anix-update")?;
    let archive_name = format!("anix-{tag}-{target}.tar.gz");
    download_release_assets(repo, tag, &archive_name, tmp.path())?;
    verify_sha256(
        &tmp.path().join(&archive_name),
        &tmp.path().join("SHA256SUMS.txt"),
    )?;
    extract_tar_gz(&tmp.path().join(&archive_name), tmp.path())?;

    let stage = tmp.path().join(format!("anix-{tag}-{target}"));
    let config_dir = resolve_config_dir()?;
    install_anix_from_stage(&stage, prefix, &config_dir)
}

fn install_anix_from_stage(stage: &Path, prefix: &Path, config_dir: &Path) -> Result<(), String> {
    let anix_bin = exe_name("anix");
    let anix_src = stage.join("bin").join(&anix_bin);
    if !anix_src.is_file() {
        return Err(format!(
            "unexpected archive layout: missing {}",
            anix_src.display()
        ));
    }
    atomic_install_exec(&anix_src, &prefix.join("bin").join(&anix_bin))?;

    let libexec_src = stage.join("libexec").join("anix");
    let libexec_dst = prefix.join("libexec").join("anix");
    for base in ["msh", "anix-approve", "anix-hook", "anix-provider"] {
        let bin = exe_name(base);
        let src = libexec_src.join(&bin);
        if src.is_file() {
            atomic_install_exec(&src, &libexec_dst.join(&bin))?;
        }
    }

    let tools_src = libexec_src.join("tools");
    let tools_dst = libexec_dst.join("tools");
    if let Ok(entries) = fs::read_dir(&tools_src) {
        for entry in entries.flatten() {
            let src = entry.path();
            if src.is_file() {
                atomic_install_exec(&src, &tools_dst.join(entry.file_name()))?;
            }
        }
    }

    // Ensure default Layer 2 pre-context.d hooks are present without clobbering user masks.
    let hooks_dir = config_dir.join("hooks").join("pre-context.d");
    let hook_bin = libexec_dst.join(exe_name("anix-hook"));
    if hook_bin.is_file() {
        fs::create_dir_all(&hooks_dir)
            .map_err(|e| format!("failed to create {}: {e}", hooks_dir.display()))?;
        for base in ["10-agents-md", "15-memory", "20-skills", "30-tips"] {
            let hook_name = exe_name(base);
            let link = hooks_dir.join(&hook_name);
            if fs::symlink_metadata(&link).is_err() {
                crate::platform::enable_builtin_hook(&hook_bin, &link).map_err(|e| {
                    format!(
                        "failed to link hook {} -> {}: {e}",
                        link.display(),
                        hook_bin.display()
                    )
                })?;
            }
        }
    }

    // Create starter config.toml only on fresh installs (never overwrite existing user config).
    let config_file = config_dir.join("config.toml");
    if !config_file.exists() {
        fs::create_dir_all(config_dir)
            .map_err(|e| format!("failed to create {}: {e}", config_dir.display()))?;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        if let Ok(mut f) = crate::platform::open_private_file(&mut opts, &config_file) {
            use std::io::Write as _;
            let _ = f.write_all(STARTER_ANIX_CONFIG.as_bytes());
        }
    }

    // Install default bash.agent only if not already present.
    let bash_src = stage.join("examples").join("bash.agent");
    let bash_dst = config_dir.join("agents").join("bash.agent");
    if bash_src.is_file() && !bash_dst.exists() {
        atomic_install_exec(&bash_src, &bash_dst)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_tags_and_redirect_urls() {
        assert_eq!(normalize_tag("0.0.2"), "v0.0.2");
        assert_eq!(normalize_tag("v0.0.10"), "v0.0.10");
        assert!(versions_match("0.0.2", "v0.0.2"));
        assert!(versions_match("v0.0.10", "0.0.10"));
        assert!(!versions_match("0.0.1", "v0.0.2"));
        assert!(is_current_at_least("0.0.10", "v0.0.9"));
        assert!(is_current_at_least("0.0.2", "v0.0.1"));
        assert!(!is_current_at_least("0.0.9", "v0.0.10"));
        assert!(is_current_at_least("0.0.6-dev.67e24af", "v0.0.5"));
        assert!(!is_current_at_least("0.0.6-dev.67e24af", "v0.0.6"));
        assert_eq!(
            agent_release_stem("v0.0.6", "aarch64-apple-darwin"),
            "anix-agent-v0.0.6-aarch64-apple-darwin"
        );

        assert_eq!(
            parse_anix_version_output("anix 0.0.10 (ir_version=1)\n"),
            Some("0.0.10".to_owned())
        );
        assert_eq!(
            extract_tag_from_redirect_url(
                "https://github.com/Luthics/anix-agent/releases/tag/v0.0.2"
            ),
            Some("v0.0.2".to_owned())
        );
        assert_eq!(
            extract_tag_from_redirect_url("https://github.com/Luthics/anix-agent/releases"),
            None
        );
        assert!(detect_target().is_ok());
    }

    #[test]
    fn verifies_sha256_and_rejects_tampered_archives() {
        let tmp = TempDirGuard::new("anix-update-sha").expect("tmp dir");
        let archive = tmp.path().join("anix-agent-v0.0.6-test.tar.gz");
        let sums = tmp.path().join("SHA256SUMS.txt");
        fs::write(&archive, b"abc").expect("write archive");
        // Standard NIST FIPS 180-4 SHA-256 test vector for "abc".
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        fs::write(&sums, format!("{hex}  anix-agent-v0.0.6-test.tar.gz\n")).expect("write sums");
        verify_sha256(&archive, &sums).expect("valid checksum");

        fs::write(&archive, b"tampered payload").expect("tamper");
        assert!(verify_sha256(&archive, &sums).is_err());
    }

    #[test]
    fn installs_staged_anix_and_agent_archives_atomically() {
        let tmp = TempDirGuard::new("anix-update-stage").expect("tmp dir");
        let prefix = tmp.path().join("prefix");
        let cfg = tmp.path().join("config");

        // Stage unified anix-agent
        let agent_stage = tmp.path().join("agent-stage");
        fs::create_dir_all(agent_stage.join("bin")).expect("mkdir");
        let agent_bin = exe_name("anix-agent");
        fs::write(agent_stage.join("bin").join(&agent_bin), b"agent-bin").expect("write");
        install_agent_from_stage(&agent_stage, &prefix).expect("install agent");
        assert_eq!(
            fs::read(prefix.join("bin").join(&agent_bin)).expect("read"),
            b"agent-bin"
        );
        assert!(crate::platform::is_executable(
            &prefix.join("bin").join(&agent_bin)
        ));

        // Stage anix full FHS layout including asub & aedit
        let anix_stage = tmp.path().join("anix-stage");
        fs::create_dir_all(anix_stage.join("bin")).expect("mkdir");
        fs::create_dir_all(anix_stage.join("libexec/anix/tools")).expect("mkdir");
        fs::create_dir_all(anix_stage.join("examples")).expect("mkdir");
        let anix_bin = exe_name("anix");
        fs::write(anix_stage.join("bin").join(&anix_bin), b"anix-bin").expect("write");
        for b in ["msh", "anix-approve", "anix-hook", "anix-provider"] {
            fs::write(
                anix_stage.join("libexec/anix").join(exe_name(b)),
                b.as_bytes(),
            )
            .expect("write");
        }
        for t in ["aview", "aclr", "aplan", "asub", "aedit"] {
            fs::write(
                anix_stage.join("libexec/anix/tools").join(exe_name(t)),
                t.as_bytes(),
            )
            .expect("write");
        }
        fs::write(
            anix_stage.join("examples/bash.agent"),
            b"#!/usr/bin/env anix\n",
        )
        .expect("write");

        install_anix_from_stage(&anix_stage, &prefix, &cfg).expect("install anix");
        assert!(prefix.join("bin").join(&anix_bin).is_file());
        assert!(
            prefix
                .join("libexec/anix/tools")
                .join(exe_name("asub"))
                .is_file()
        );
        assert!(
            prefix
                .join("libexec/anix/tools")
                .join(exe_name("aedit"))
                .is_file()
        );
        assert!(
            prefix
                .join("libexec/anix")
                .join(exe_name("anix-provider"))
                .is_file()
        );
        let tips_hook = cfg.join("hooks/pre-context.d").join(exe_name("30-tips"));
        #[cfg(unix)]
        {
            assert!(tips_hook.is_symlink());
        }
        #[cfg(windows)]
        {
            assert!(tips_hook.is_file());
        }
        assert!(cfg.join("config.toml").is_file());
        assert!(cfg.join("agents/bash.agent").is_file());

        // Existing bash.agent and config.toml must not be clobbered on subsequent updates.
        fs::write(cfg.join("config.toml"), b"# custom\n").expect("customize cfg");
        fs::write(cfg.join("agents/bash.agent"), b"custom-agent").expect("customize");
        install_anix_from_stage(&anix_stage, &prefix, &cfg).expect("reinstall anix");
        assert_eq!(
            fs::read(cfg.join("config.toml")).expect("read cfg"),
            b"# custom\n"
        );
        assert_eq!(
            fs::read(cfg.join("agents/bash.agent")).expect("read"),
            b"custom-agent"
        );
    }

    #[test]
    fn parses_update_cli_subcommand_flags() {
        use crate::cli::{Cli, SubCommand};
        use clap::Parser;

        let cli = Cli::try_parse_from([
            "anix-agent",
            "update",
            "--check",
            "--version",
            "v0.0.6",
            "--anix-version",
            "v0.0.14",
            "--agent-only",
            "--force",
        ])
        .expect("parse update flags");
        match cli.command {
            Some(SubCommand::Update {
                check,
                version,
                anix_version,
                agent_only,
                anix_only,
                force,
                ..
            }) => {
                assert!(check);
                assert_eq!(version.as_deref(), Some("v0.0.6"));
                assert_eq!(anix_version.as_deref(), Some("v0.0.14"));
                assert!(agent_only);
                assert!(!anix_only);
                assert!(force);
            }
            other => panic!("unexpected subcommand: {other:?}"),
        }
    }
}
