use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());

    // Emit rerun-if-changed for git HEAD & active branch ref so dev builds pick up every new commit.
    if let Some(git_head) = git_stdout(&["rev-parse", "--git-path", "HEAD"]) {
        let head_path = PathBuf::from(&git_head);
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(content) = std::fs::read_to_string(&head_path)
            && let Some(ref_name) = content.trim().strip_prefix("ref: ")
            && let Some(ref_path) = git_stdout(&["rev-parse", "--git-path", ref_name.trim()])
        {
            println!("cargo:rerun-if-changed={ref_path}");
        }
    }

    let app_version = if pkg_version.contains("-dev") {
        match git_stdout(&["rev-parse", "--short=7", "HEAD"]) {
            Some(hash) if !hash.is_empty() => format!("{pkg_version}.{hash}"),
            _ => pkg_version,
        }
    } else {
        pkg_version
    };

    println!("cargo:rustc-env=ANIX_APP_VERSION={app_version}");
}

fn git_stdout(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}
