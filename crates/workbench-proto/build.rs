use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=GITHUB_REF_TYPE");
    println!("cargo:rerun-if-env-changed=GITHUB_REF_NAME");

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());

    // Emit rerun-if-changed for git HEAD, active branch ref, and tags so dev builds track every
    // new commit and immediately flip to the clean release version once the release tag is created.
    if let Some(git_head) = git_stdout(&["rev-parse", "--git-path", "HEAD"]) {
        let head_path = PathBuf::from(&git_head);
        if head_path.exists() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(content) = std::fs::read_to_string(&head_path)
                && let Some(ref_name) = content.trim().strip_prefix("ref: ")
                && let Some(ref_path) = git_stdout(&["rev-parse", "--git-path", ref_name.trim()])
                && PathBuf::from(&ref_path).exists()
            {
                println!("cargo:rerun-if-changed={ref_path}");
            }
        }
    }
    for rel in ["refs/tags", "packed-refs"] {
        if let Some(path) = git_stdout(&["rev-parse", "--git-path", rel])
            && PathBuf::from(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    let head_short = git_stdout(&["rev-parse", "--short=7", "HEAD"]);
    let expected_tag = format!("v{pkg_version}");
    let exact_release_tag = is_github_release_tag(&expected_tag)
        || git_stdout(&["tag", "--points-at", "HEAD"])
            .is_some_and(|tags| tags.lines().any(|t| t.trim() == expected_tag));
    let release_tag_exists = !exact_release_tag
        && git_stdout(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{expected_tag}"),
        ])
        .is_some();

    let app_version = resolve_app_version(
        &pkg_version,
        head_short.as_deref(),
        exact_release_tag,
        release_tag_exists,
    );

    println!("cargo:rustc-env=ANIX_APP_VERSION={app_version}");
}

fn is_github_release_tag(expected_tag: &str) -> bool {
    env::var("GITHUB_REF_TYPE").ok().as_deref() == Some("tag")
        && env::var("GITHUB_REF_NAME").ok().as_deref() == Some(expected_tag)
}

fn resolve_app_version(
    pkg_version: &str,
    head_short: Option<&str>,
    exact_release_tag: bool,
    release_tag_exists: bool,
) -> String {
    let Some(hash) = head_short.filter(|h| !h.is_empty()) else {
        // Source tarball / non-git build: keep Cargo.toml version verbatim.
        return pkg_version.to_owned();
    };
    if pkg_version.contains("-dev") {
        return format!("{pkg_version}.{hash}");
    }
    if exact_release_tag {
        return pkg_version.to_owned();
    }
    // Untagged commit while Cargo.toml still holds a release version:
    // - If `v<pkg_version>` already exists on an earlier commit, emit `<next-patch>-dev.<hash>`
    //   so SemVer ordering stays strictly `> <pkg_version>` and `< <next-patch>`.
    // - If `v<pkg_version>` does not exist yet (already bumped ahead of tagging), emit
    //   `<pkg_version>-dev.<hash>`.
    if release_tag_exists && let Some(next_patch) = bump_patch_semver(pkg_version) {
        return format!("{next_patch}-dev.{hash}");
    }
    if pkg_version.contains('-') {
        format!("{pkg_version}.dev.{hash}")
    } else {
        format!("{pkg_version}-dev.{hash}")
    }
}

fn bump_patch_semver(version: &str) -> Option<String> {
    if version.contains('-') || version.contains('+') {
        return None;
    }
    let mut parts = version.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(format!("{major}.{minor}.{}", patch.checked_add(1)?))
}

fn git_stdout(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}
