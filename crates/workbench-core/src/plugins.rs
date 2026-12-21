//! POSIX-native Plugin Discovery & Installation (`${XDG_DATA_HOME}/anix-agent/plugins/<id>/`).
//!
//! Design principles:
//! - **Filesystem is the registry**: installing a plugin is placing a directory containing
//!   `manifest.json` under `plugins/<id>/`; uninstalling is removing that directory.
//! - **Zero SDK / Zero ABI / Zero in-process plugin runtime**:
//!   - Optional static UI (`entry`, e.g. `ui/index.html`) is served over authenticated HTTP and
//!     talks to the core via `/api/store/ns/<ns>`.
//!   - Optional CLI executable (`bin`, e.g. `bin/my-plugin`) runs as a standard POSIX subprocess
//!     inheriting `stdin`/`stdout`/`stderr` with `ANIX_AGENT_BIN`, `ANIX_PLUGIN_DIR`, etc.
//! - **Code never auto-syncs across Hive**: Hive syncs only opted-in `PeerStore` data namespaces.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use workbench_proto::{ensure_dir_0700, xdg_data_root};

use crate::peer_store::validate_namespace;

/// Optional `@mention` registration declared in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMentionSpec {
    /// Short mention prefix (e.g. `tree` -> matches `@tree` and `@tree:<subkey>`).
    pub prefix: String,
    /// Optional PeerStore namespace queried for autocomplete & per-turn `<anix-ref>` attachment.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional key prefix prepended when resolving `@<prefix>:<subkey>` (e.g. `node/`).
    #[serde(default)]
    pub key_prefix: Option<String>,
}

/// Declarative manifest read from `<plugins_dir>/<id>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Optional icon hint for the WebUI sidebar (e.g. `git-branch`, `puzzle`, `book-open`, `layers`).
    #[serde(default)]
    pub icon: Option<String>,
    /// Optional relative path to static HTML entrypoint (e.g. `ui/index.html`).
    #[serde(default)]
    pub entry: Option<String>,
    /// Optional relative path to executable CLI script/binary (e.g. `bin/tech-tree`).
    #[serde(default)]
    pub bin: Option<String>,
    /// Optional relative path to a Markdown context/skill file (e.g. `SKILL.md`) injected once
    /// into a session when triggered via `@mention`.
    #[serde(default)]
    pub context: Option<String>,
    /// Optional `@mention` prefix & PeerStore lookup spec for Composer completion and auto-injection.
    #[serde(default)]
    pub mention: Option<PluginMentionSpec>,
    /// PeerStore namespaces this plugin reads/writes (used for UX hints & sync policy toggles).
    #[serde(default)]
    pub namespaces: Vec<String>,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

/// Discovered plugin metadata returned to API / CLI callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub has_ui: bool,
    pub has_bin: bool,
}

/// Validate a plugin ID (`[a-z0-9][a-z0-9._-]{0,63}`, no `..`).
pub fn validate_plugin_id(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 64 {
        return Err("plugin id must be 1..=64 characters".to_owned());
    }
    if clean.contains("..") || clean.starts_with('.') || clean.ends_with('.') {
        return Err(format!("invalid plugin id `{raw}`"));
    }
    let bytes = clean.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(format!(
            "plugin id `{raw}` must start with an ASCII letter or digit"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "plugin id `{raw}` may only contain [a-z0-9._-]"
        ));
    }
    Ok(clean)
}

/// Validate a relative path inside a plugin directory (rejects absolute paths, `..`, backslashes).
pub fn validate_plugin_rel_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.len() > 240 || trimmed.contains('\\') {
        return Err(format!("invalid plugin relative path `{raw}`"));
    }
    let path = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => return Err(format!("unsafe plugin relative path `{raw}`")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("empty plugin relative path `{raw}`"));
    }
    Ok(clean)
}

/// Default plugin root `${XDG_DATA_HOME}/anix-agent/plugins`.
pub fn default_plugins_dir() -> Result<PathBuf, String> {
    let data = xdg_data_root().ok_or_else(|| "cannot resolve XDG data directory".to_owned())?;
    Ok(data.join("anix-agent").join("plugins"))
}

/// Resolve an asset or executable path safely contained inside `plugin_dir`.
pub fn resolve_contained_plugin_path(plugin_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let clean_rel = validate_plugin_rel_path(rel)?;
    let canon_root = fs::canonicalize(plugin_dir)
        .map_err(|e| format!("canonicalize plugin dir `{}`: {e}", plugin_dir.display()))?;
    let target = canon_root.join(&clean_rel);
    let canon_target = fs::canonicalize(&target)
        .map_err(|e| format!("missing plugin asset `{}`: {e}", clean_rel.display()))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(format!(
            "plugin path `{}` escapes plugin root",
            clean_rel.display()
        ));
    }
    if !canon_target.is_file() {
        return Err(format!(
            "plugin path `{}` is not a regular file",
            clean_rel.display()
        ));
    }
    Ok(canon_target)
}

fn load_plugin_from_dir(dir: &Path) -> Result<InstalledPlugin, String> {
    let manifest_path = dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("read `{}`: {e}", manifest_path.display()))?;
    let mut manifest: PluginManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("parse `{}`: {e}", manifest_path.display()))?;
    manifest.id = validate_plugin_id(&manifest.id)?;
    manifest.name = manifest.name.trim().to_owned();
    if manifest.name.is_empty() {
        manifest.name = manifest.id.clone();
    }
    manifest.namespaces = manifest
        .namespaces
        .into_iter()
        .filter_map(|ns| validate_namespace(&ns).ok())
        .collect();
    if let Some(ref mut m) = manifest.mention {
        let pfx = m.prefix.trim().to_ascii_lowercase();
        if validate_plugin_id(&pfx).is_ok() {
            m.prefix = pfx;
            m.namespace = m
                .namespace
                .as_deref()
                .and_then(|ns| validate_namespace(ns).ok());
        } else {
            manifest.mention = None;
        }
    }

    let has_ui = manifest
        .entry
        .as_deref()
        .is_some_and(|e| resolve_contained_plugin_path(dir, e).is_ok());
    let has_bin = manifest
        .bin
        .as_deref()
        .is_some_and(|b| resolve_contained_plugin_path(dir, b).is_ok());

    Ok(InstalledPlugin {
        manifest,
        dir: dir.to_path_buf(),
        has_ui,
        has_bin,
    })
}

/// Discover all valid plugins installed under `plugins_dir`, sorted by ID.
pub fn discover_plugins(plugins_dir: &Path) -> Vec<InstalledPlugin> {
    let Ok(rd) = fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(dir_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(expected_id) = validate_plugin_id(dir_name) else {
            continue;
        };
        if let Ok(mut plugin) = load_plugin_from_dir(&path) {
            // Directory name is canonical install ID so duplicate copies never collide.
            plugin.manifest.id = expected_id;
            out.push(plugin);
        }
    }
    out.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    out
}

/// Load a single installed plugin by ID.
pub fn load_plugin(plugins_dir: &Path, id: &str) -> Result<InstalledPlugin, String> {
    let clean_id = validate_plugin_id(id)?;
    let dir = plugins_dir.join(&clean_id);
    if !dir.is_dir() {
        return Err(format!("plugin `{clean_id}` is not installed"));
    }
    let mut plugin = load_plugin_from_dir(&dir)?;
    plugin.manifest.id = clean_id;
    Ok(plugin)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create dir `{}`: {e}", dst.display()))?;
    let rd = fs::read_dir(src).map_err(|e| format!("read dir `{}`: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("read entry in `{}`: {e}", src.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("stat `{}`: {e}", entry.path().display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "copy `{}` -> `{}`: {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if let Ok(meta) = fs::metadata(&src_path) {
                    let mode = meta.permissions().mode() & 0o755;
                    let _ = fs::set_permissions(&dst_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }
    Ok(())
}

/// Install (or upgrade in-place) a plugin directory containing `manifest.json` into `plugins_dir`.
pub fn install_plugin_dir(
    src_dir: &Path,
    plugins_dir: &Path,
    id_override: Option<&str>,
) -> Result<InstalledPlugin, String> {
    if !src_dir.is_dir() {
        return Err(format!(
            "plugin source `{}` is not a directory",
            src_dir.display()
        ));
    }
    let preview = load_plugin_from_dir(src_dir)?;
    let target_id = match id_override {
        Some(raw) => validate_plugin_id(raw)?,
        None => preview.manifest.id.clone(),
    };
    let _ = ensure_dir_0700(plugins_dir);
    let dst = plugins_dir.join(&target_id);
    if dst.exists() {
        fs::remove_dir_all(&dst)
            .map_err(|e| format!("replace existing plugin `{}`: {e}", dst.display()))?;
    }
    copy_dir_recursive(src_dir, &dst)?;
    load_plugin(plugins_dir, &target_id)
}

/// Remove an installed plugin directory (leaves PeerStore data intact!).
pub fn remove_plugin(plugins_dir: &Path, id: &str) -> Result<bool, String> {
    let clean_id = validate_plugin_id(id)?;
    let dst = plugins_dir.join(&clean_id);
    if !dst.exists() {
        return Ok(false);
    }
    fs::remove_dir_all(&dst).map_err(|e| format!("remove plugin `{clean_id}`: {e}"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn discover_install_containment_and_remove_plugins() {
        let root = std::env::temp_dir().join(format!("anix-plugins-test-{}", Uuid::new_v4().simple()));
        let src = root.join("src-demo");
        let plugins_dir = root.join("plugins");
        fs::create_dir_all(src.join("ui")).unwrap();
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(
            src.join("manifest.json"),
            r#"{
              "id": "demo-board",
              "name": "Demo Board",
              "version": "1.0.0",
              "entry": "ui/index.html",
              "bin": "bin/demo",
              "namespaces": ["demo_board", "../invalid"]
            }"#,
        )
        .unwrap();
        fs::write(src.join("ui/index.html"), "<h1>Hello</h1>").unwrap();
        fs::write(src.join("bin/demo"), "#!/bin/sh\necho ok\n").unwrap();

        let installed = install_plugin_dir(&src, &plugins_dir, None).unwrap();
        assert_eq!(installed.manifest.id, "demo-board");
        assert_eq!(installed.manifest.namespaces, vec!["demo_board".to_owned()]);
        assert!(installed.has_ui);
        assert!(installed.has_bin);

        let listed = discover_plugins(&plugins_dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].manifest.name, "Demo Board");

        // Safe path resolves; traversal is rejected.
        assert!(resolve_contained_plugin_path(&installed.dir, "ui/index.html").is_ok());
        assert!(resolve_contained_plugin_path(&installed.dir, "../manifest.json").is_err());
        assert!(validate_plugin_id("../evil").is_err());

        assert!(remove_plugin(&plugins_dir, "demo-board").unwrap());
        assert!(discover_plugins(&plugins_dir).is_empty());

        let _ = fs::remove_dir_all(root);
    }
}
