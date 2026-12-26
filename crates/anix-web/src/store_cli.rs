//! CLI commands for the Peer-Equal Synced Store (`anix-agent store`) and
//! POSIX-native Plugin Host (`anix-agent plugin`).
//!
//! Offline-first by design:
//! - `anix-agent store`: when `anix-agent daemon` is running locally, mutations route over
//!   `host.web.sock` so the daemon writes atomically AND broadcasts records to online Hive peers.
//!   When daemon is stopped, reads/writes fall back seamlessly to local `PeerStore`.
//! - `anix-agent plugin`: filesystem-based discovery (`${XDG_DATA_HOME}/anix-agent/plugins/<id>`),
//!   zero SDK/ABI, and POSIX subprocess execution (`anix-agent plugin run <id> [args...]`) with
//!   standard `ANIX_*` environment variables and stdio/exit-code passthrough.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use workbench_core::hostclient::HostClient;
use workbench_core::peer_store::{PeerStore, StoreRecord, validate_namespace, validate_record_key};
use workbench_core::plugins::{
    PluginAccessLevel, PluginPermissionStore, default_plugins_dir, discover_plugins,
    install_plugin_dir, load_plugin, remove_plugin, resolve_contained_plugin_exe,
};

use crate::local_web_ipc_json;

/// CLI arguments for `anix-agent store`.
#[derive(Debug, Args)]
pub struct StoreCliArgs {
    /// Optional host daemon socket path (defaults to `<state dir>/anix-agent/host.sock`).
    #[arg(
        long = "socket",
        env = "ANIX_AGENT_SOCKET",
        value_name = "PATH",
        global = true
    )]
    pub socket: Option<PathBuf>,

    /// Emit raw JSON output for scripting and agent consumption.
    #[arg(long = "json", global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub action: StoreAction,
}

#[derive(Debug, Subcommand)]
pub enum StoreAction {
    /// List local namespaces, record counts, checksums, and Hive sync status.
    Namespaces,
    /// List records in a namespace.
    List {
        /// Namespace name (e.g. `tech_tree`, `memory`).
        ns: String,
        /// Optional key prefix filter (e.g. `node/anix/`).
        #[arg(long = "prefix")]
        prefix: Option<String>,
        /// Include deleted tombstones.
        #[arg(long = "include-deleted")]
        include_deleted: bool,
    },
    /// Get a single record by namespace and key.
    Get {
        /// Namespace name.
        ns: String,
        /// Record key.
        key: String,
    },
    /// Put (insert or update) a JSON record.
    Put {
        /// Namespace name.
        ns: String,
        /// Record key.
        key: String,
        /// Inline JSON value (e.g. `'{"status":"done"}'`).
        #[arg(long = "value", value_name = "JSON")]
        value: Option<String>,
        /// Read JSON value from a file path.
        #[arg(long = "file", value_name = "PATH", conflicts_with = "value")]
        file: Option<PathBuf>,
        /// Read JSON value from stdin.
        #[arg(long = "stdin", conflicts_with_all = ["value", "file"])]
        stdin: bool,
    },
    /// Delete a record (writes an LWW tombstone so deletion replicates across peers).
    Delete {
        /// Namespace name.
        ns: String,
        /// Record key.
        key: String,
    },
    /// Inspect or update per-namespace peer-equal Hive sync opt-in policy.
    Policy {
        /// Enable Hive sync for one or more namespaces.
        #[arg(long = "enable", value_name = "NS")]
        enable: Vec<String>,
        /// Disable Hive sync for one or more namespaces (keeps local data intact).
        #[arg(long = "disable", value_name = "NS")]
        disable: Vec<String>,
    },
    /// Trigger immediate bidirectional anti-entropy sync with online Hive peers.
    Sync {
        /// Optionally restrict sync to a single namespace.
        #[arg(long = "ns")]
        ns: Option<String>,
    },
}

/// CLI arguments for `anix-agent plugin` (POSIX directory plugins).
#[derive(Debug, Args)]
pub struct PluginCliArgs {
    /// Optional host daemon socket path forwarded via `ANIX_AGENT_SOCKET`.
    #[arg(
        long = "socket",
        env = "ANIX_AGENT_SOCKET",
        value_name = "PATH",
        global = true
    )]
    pub socket: Option<PathBuf>,

    /// Emit raw JSON output where applicable.
    #[arg(long = "json", global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub action: PluginAction,
}

#[derive(Debug, Subcommand)]
pub enum PluginAction {
    /// List installed plugins discovered under `${XDG_DATA_HOME}/anix-agent/plugins/`.
    #[command(alias = "list")]
    Ls,
    /// Show detailed metadata, permissions, capabilities, and full SKILL.md context for a plugin.
    Info {
        /// Installed plugin ID.
        id: String,
    },
    /// Install (or update) a plugin directory containing `manifest.json`.
    Install {
        /// Path to the plugin source directory.
        path: PathBuf,
        /// Optional override for the installed plugin ID.
        #[arg(long = "id")]
        id: Option<String>,
    },
    /// Remove an installed plugin directory (preserves all PeerStore data).
    #[command(alias = "rm")]
    Remove {
        /// Installed plugin ID.
        id: String,
    },
    /// Execute a plugin's POSIX CLI binary (`manifest.bin`) with `ANIX_*` env and stdio passthrough.
    Run {
        /// Installed plugin ID.
        id: String,
        /// Arguments forwarded verbatim to the plugin executable.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show declared permission scopes and currently granted scopes on this host for a plugin.
    Perms {
        /// Installed plugin ID.
        id: String,
    },
    /// Grant a declared permission scope for a plugin locally on this host (e.g. `control`).
    Grant {
        /// Installed plugin ID.
        id: String,
        /// Permission scope declared in the plugin's manifest.json.
        scope: String,
    },
    /// Revoke a permission scope for a plugin locally on this host.
    Revoke {
        /// Installed plugin ID.
        id: String,
        /// Permission scope to revoke.
        scope: String,
    },
}

fn resolve_host_sock(explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(HostClient::default_socket_path)
}

fn resolve_web_sock(explicit_host_sock: Option<&Path>) -> PathBuf {
    let host_sock = resolve_host_sock(explicit_host_sock);
    HostClient::web_socket_path(&host_sock)
}

fn local_node_fallback_name() -> String {
    if let Ok(v) = std::env::var("ANIX_NODE")
        && !v.trim().is_empty()
    {
        return v.trim().to_owned();
    }
    if let Ok(v) = std::env::var("HOSTNAME")
        && !v.trim().is_empty()
    {
        return v.trim().to_owned();
    }
    "local".to_owned()
}

fn encode_uri_path_segments(key: &str) -> String {
    key.split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn wf_name_query_suffix() -> String {
    match std::env::var(anix_workflow::ENV_WF_NAME) {
        Ok(v) if !v.trim().is_empty() => format!("?wf_name={}", percent_encode_segment(v.trim())),
        _ => String::new(),
    }
}

fn put_record_auto(
    web_sock: &Path,
    ns: &str,
    key: &str,
    value: Value,
) -> Result<(StoreRecord, bool), String> {
    let clean_ns = validate_namespace(ns)?;
    let clean_key = validate_record_key(key)?;
    let path = format!(
        "/api/store/ns/{}/{}{}",
        percent_encode_segment(&clean_ns),
        encode_uri_path_segments(&clean_key),
        wf_name_query_suffix()
    );
    let body = json!({ "value": value }).to_string();
    if let Ok((status, resp)) = local_web_ipc_json(web_sock, "PUT", &path, Some(&body)) {
        if status == 200 {
            let parsed: Value =
                serde_json::from_str(&resp).map_err(|e| format!("invalid daemon response: {e}"))?;
            let rec: StoreRecord = serde_json::from_value(
                parsed
                    .get("record")
                    .cloned()
                    .ok_or_else(|| "daemon response missing `record`".to_owned())?,
            )
            .map_err(|e| format!("invalid record payload: {e}"))?;
            return Ok((rec, true));
        }
        return Err(format!("daemon returned HTTP {status}: {resp}"));
    }

    let store = PeerStore::open_default()?;
    let origin = local_node_fallback_name();
    let rec = store.put_record(&clean_ns, &clean_key, &origin, value)?;
    Ok((rec, false))
}

fn delete_record_auto(web_sock: &Path, ns: &str, key: &str) -> Result<(StoreRecord, bool), String> {
    let clean_ns = validate_namespace(ns)?;
    let clean_key = validate_record_key(key)?;
    let path = format!(
        "/api/store/ns/{}/{}{}",
        percent_encode_segment(&clean_ns),
        encode_uri_path_segments(&clean_key),
        wf_name_query_suffix()
    );
    if let Ok((status, resp)) = local_web_ipc_json(web_sock, "DELETE", &path, None) {
        if status == 200 {
            let parsed: Value =
                serde_json::from_str(&resp).map_err(|e| format!("invalid daemon response: {e}"))?;
            let rec: StoreRecord = serde_json::from_value(
                parsed
                    .get("record")
                    .cloned()
                    .ok_or_else(|| "daemon response missing `record`".to_owned())?,
            )
            .map_err(|e| format!("invalid record payload: {e}"))?;
            return Ok((rec, true));
        }
        return Err(format!("daemon returned HTTP {status}: {resp}"));
    }

    let store = PeerStore::open_default()?;
    let origin = local_node_fallback_name();
    let rec = store.delete_record(&clean_ns, &clean_key, &origin)?;
    Ok((rec, false))
}

pub fn run_store(args: StoreCliArgs) -> ExitCode {
    let web_sock = resolve_web_sock(args.socket.as_deref());
    let as_json = args.json;

    match args.action {
        StoreAction::Namespaces => {
            if let Ok((200, body)) =
                local_web_ipc_json(&web_sock, "GET", "/api/store/namespaces", None)
            {
                if as_json {
                    println!("{body}");
                    return ExitCode::SUCCESS;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    let node_id = v.get("node_id").and_then(Value::as_str).unwrap_or("local");
                    let peers = v.get("online_peers").and_then(Value::as_u64).unwrap_or(0);
                    println!("◈ PeerStore (node={node_id}, online_peers={peers})");
                    if let Some(arr) = v.get("namespaces").and_then(Value::as_array) {
                        for ns in arr {
                            let name = ns.get("ns").and_then(Value::as_str).unwrap_or("-");
                            let live = ns.get("live_count").and_then(Value::as_u64).unwrap_or(0);
                            let total = ns.get("total_count").and_then(Value::as_u64).unwrap_or(0);
                            let sync = ns
                                .get("sync_enabled")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let csum = ns.get("checksum").and_then(Value::as_str).unwrap_or("-");
                            println!(
                                "  {:<20} live={:<5} total={:<5} hive_sync={:<5} checksum={csum}",
                                name,
                                live,
                                total,
                                if sync { "on" } else { "off" }
                            );
                        }
                    }
                    return ExitCode::SUCCESS;
                }
            }

            let store = match PeerStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent store: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let policy = store.load_policy();
            let namespaces = store.list_namespaces();
            if as_json {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "offline": true,
                        "sync_namespaces": policy.sync_namespaces,
                        "namespaces": namespaces,
                    })
                );
            } else {
                println!(
                    "◈ PeerStore (offline local mode: {})",
                    store.root().display()
                );
                for ns in namespaces {
                    println!(
                        "  {:<20} live={:<5} total={:<5} hive_sync={:<5} checksum={}",
                        ns.ns,
                        ns.live_count,
                        ns.total_count,
                        if ns.sync_enabled { "on" } else { "off" },
                        ns.checksum
                    );
                }
            }
            ExitCode::SUCCESS
        }
        StoreAction::List {
            ns,
            prefix,
            include_deleted,
        } => {
            let store = match PeerStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent store list: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let records = match store.list_records(&ns, include_deleted, prefix.as_deref()) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("anix-agent store list: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&records).unwrap_or_else(|_| "[]".to_owned())
                );
            } else {
                for r in records {
                    let del = if r.deleted { " [deleted]" } else { "" };
                    println!("{}  ts={}  origin={}{del}", r.key, r.ts_ms, r.origin_node);
                }
            }
            ExitCode::SUCCESS
        }
        StoreAction::Get { ns, key } => {
            let store = match PeerStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent store get: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match store.get_record(&ns, &key) {
                Ok(Some(rec)) => {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&rec).unwrap_or_default());
                    } else {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rec.value).unwrap_or_default()
                        );
                    }
                    ExitCode::SUCCESS
                }
                Ok(None) => {
                    eprintln!("anix-agent store get: record `{ns}/{key}` not found");
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("anix-agent store get: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        StoreAction::Put {
            ns,
            key,
            value,
            file,
            stdin,
        } => {
            let raw = if let Some(v) = value {
                v
            } else if let Some(path) = file {
                match fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("anix-agent store put: read `{}`: {err}", path.display());
                        return ExitCode::FAILURE;
                    }
                }
            } else if stdin {
                use std::io::Read as _;
                let mut buf = String::new();
                if let Err(err) = std::io::stdin().read_to_string(&mut buf) {
                    eprintln!("anix-agent store put: read stdin: {err}");
                    return ExitCode::FAILURE;
                }
                buf
            } else {
                eprintln!(
                    "anix-agent store put: provide `--value <JSON>`, `--file <PATH>`, or `--stdin`"
                );
                return ExitCode::from(2);
            };

            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("anix-agent store put: invalid JSON: {err}");
                    return ExitCode::from(2);
                }
            };
            match put_record_auto(&web_sock, &ns, &key, parsed) {
                Ok((rec, via_daemon)) => {
                    if as_json {
                        println!(
                            "{}",
                            json!({ "ok": true, "via_daemon": via_daemon, "record": rec })
                        );
                    } else {
                        let mode = if via_daemon {
                            "daemon+hive"
                        } else {
                            "offline-local"
                        };
                        println!(
                            "◈ put {}/{} (ts={}, origin={}, mode={mode})",
                            rec.ns, rec.key, rec.ts_ms, rec.origin_node
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent store put: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        StoreAction::Delete { ns, key } => match delete_record_auto(&web_sock, &ns, &key) {
            Ok((rec, via_daemon)) => {
                if as_json {
                    println!(
                        "{}",
                        json!({ "ok": true, "via_daemon": via_daemon, "record": rec })
                    );
                } else {
                    println!(
                        "◈ deleted {}/{} (tombstone ts={})",
                        rec.ns, rec.key, rec.ts_ms
                    );
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("anix-agent store delete: {err}");
                ExitCode::FAILURE
            }
        },
        StoreAction::Policy { enable, disable } => {
            let store = match PeerStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent store policy: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let mut pol = store.load_policy();
            let changed = !enable.is_empty() || !disable.is_empty();
            for ns in &enable {
                if let Err(err) = pol.set_synced(ns, true) {
                    eprintln!("anix-agent store policy: {err}");
                    return ExitCode::from(2);
                }
            }
            for ns in &disable {
                if let Err(err) = pol.set_synced(ns, false) {
                    eprintln!("anix-agent store policy: {err}");
                    return ExitCode::from(2);
                }
            }
            if changed {
                let body = json!({ "sync_namespaces": pol.sync_namespaces }).to_string();
                if let Ok((200, resp)) =
                    local_web_ipc_json(&web_sock, "PUT", "/api/store/policy", Some(&body))
                {
                    if as_json {
                        println!("{resp}");
                    } else {
                        println!("◈ sync_namespaces: [{}]", pol.sync_namespaces.join(", "));
                    }
                    return ExitCode::SUCCESS;
                }
                match store.save_policy(&pol) {
                    Ok(saved) => pol = saved,
                    Err(err) => {
                        eprintln!("anix-agent store policy: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            if as_json {
                println!(
                    "{}",
                    json!({ "ok": true, "sync_namespaces": pol.sync_namespaces })
                );
            } else {
                println!("◈ sync_namespaces: [{}]", pol.sync_namespaces.join(", "));
            }
            ExitCode::SUCCESS
        }
        StoreAction::Sync { ns } => {
            let body = json!({ "ns": ns }).to_string();
            match local_web_ipc_json(&web_sock, "POST", "/api/store/sync", Some(&body)) {
                Ok((200, resp)) => {
                    if as_json {
                        println!("{resp}");
                    } else if let Ok(v) = serde_json::from_str::<Value>(&resp) {
                        let rep = v.get("report").cloned().unwrap_or(Value::Null);
                        let peers = rep
                            .get("peers_checked")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let merged = rep
                            .get("merged_from_peers")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let pushed = rep
                            .get("pushed_to_peers")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        println!(
                            "◈ PeerStore sync done: peers_checked={peers}, merged_from_peers={merged}, pushed_to_peers={pushed}"
                        );
                    }
                    ExitCode::SUCCESS
                }
                Ok((status, resp)) => {
                    eprintln!("anix-agent store sync failed (HTTP {status}): {resp}");
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("anix-agent store sync: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// Strip the Windows verbatim extended-length path prefix (`\\?\C:\...` -> `C:\...`)
/// produced by `fs::canonicalize()` before passing script paths to interpreters such as
/// `node.exe` (Node.js `fs.realpathSync` fails with `EISDIR: lstat 'C:'` on `\\?\` paths).
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    path.to_str()
        .map(|s| PathBuf::from(workbench_proto::strip_windows_verbatim_prefix(s).as_ref()))
        .unwrap_or_else(|| path.to_path_buf())
}

/// Build a `std::process::Command` for a plugin executable, transparently honoring `#!` shebangs
/// on Windows so portable POSIX scripts run identically across macOS, Linux, and Windows.
pub fn build_plugin_command(bin_path: &Path, args: &[String]) -> Command {
    let exec_path = strip_windows_verbatim_prefix(bin_path);
    #[cfg(windows)]
    {
        if let Some((interp, extra)) = parse_shebang_interpreter(bin_path) {
            let mut cmd = Command::new(interp);
            for a in extra {
                cmd.arg(a);
            }
            cmd.arg(&exec_path);
            cmd.args(args);
            return cmd;
        }
    }
    let mut cmd = Command::new(&exec_path);
    cmd.args(args);
    cmd
}

/// Parse an optional `#!` first line into `(interpreter, extra_args)` for cross-platform script launch.
pub fn parse_shebang_interpreter(script_path: &Path) -> Option<(String, Vec<String>)> {
    let raw = fs::read(script_path).ok()?;
    if !raw.starts_with(b"#!") {
        return None;
    }
    let end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let line = std::str::from_utf8(&raw[2..end]).ok()?.trim();
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    let rest: Vec<String> = parts.map(str::to_owned).collect();
    if first.ends_with("/env") || first == "env" {
        let mut iter = rest.into_iter();
        let mut target = iter.next()?;
        if target == "-S" {
            target = iter.next()?;
        }
        // On Windows, `python3` is frequently installed as `python`.
        #[cfg(windows)]
        let resolved = if target == "python3" {
            "python".to_owned()
        } else {
            target
        };
        #[cfg(not(windows))]
        let resolved = target;
        Some((resolved, iter.collect()))
    } else {
        let base = Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first);
        Some((base.to_owned(), rest))
    }
}

pub fn run_plugin(args: PluginCliArgs) -> ExitCode {
    let plugins_dir = match default_plugins_dir() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("anix-agent plugin: {err}");
            return ExitCode::FAILURE;
        }
    };
    let as_json = args.json;

    match args.action {
        PluginAction::Ls => {
            let plugins = discover_plugins(&plugins_dir);
            let perm_store = PluginPermissionStore::open_default().ok();
            if as_json {
                let enriched: Vec<Value> = plugins
                    .iter()
                    .map(|p| {
                        let granted = perm_store
                            .as_ref()
                            .map(|s| s.effective_scopes(&p.manifest))
                            .unwrap_or_default();
                        json!({
                            "manifest": p.manifest,
                            "dir": p.dir,
                            "has_ui": p.has_ui,
                            "has_bin": p.has_bin,
                            "has_service": p.has_service,
                            "granted_scopes": granted,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "plugins_dir": plugins_dir.display().to_string(),
                        "plugins": enriched,
                    }))
                    .unwrap_or_default()
                );
                return ExitCode::SUCCESS;
            }
            println!("◈ Plugins ({})", plugins_dir.display());
            if plugins.is_empty() {
                println!("  (none installed; run `anix-agent plugin install <dir>`)");
                return ExitCode::SUCCESS;
            }
            for p in plugins {
                let mut cap_parts = Vec::new();
                if p.has_ui {
                    cap_parts.push("ui");
                }
                if p.has_bin {
                    cap_parts.push("cli");
                }
                if p.has_service {
                    cap_parts.push("svc");
                }
                let caps = if cap_parts.is_empty() {
                    "manifest".to_owned()
                } else {
                    cap_parts.join("+")
                };
                let granted = perm_store
                    .as_ref()
                    .map(|s| s.effective_scopes(&p.manifest))
                    .unwrap_or_default();
                let perms_str = if p.manifest.permissions.is_empty() {
                    "-".to_owned()
                } else if granted.is_empty() {
                    "none".to_owned()
                } else {
                    granted.join(",")
                };
                let ns = if p.manifest.namespaces.is_empty() {
                    "-".to_owned()
                } else {
                    p.manifest.namespaces.join(",")
                };
                let prov_caps: Vec<String> = p
                    .manifest
                    .provides
                    .iter()
                    .flat_map(|s| s.capabilities.iter().cloned())
                    .collect();
                let provides_suffix = if prov_caps.is_empty() {
                    String::new()
                } else {
                    format!("  provides=[{}]", prov_caps.join(","))
                };
                println!(
                    "  {:<18} v{:<8} [{:<10}] perms={:<14} ns={:<14} {}{provides_suffix}",
                    p.manifest.id, p.manifest.version, caps, perms_str, ns, p.manifest.name
                );
            }
            ExitCode::SUCCESS
        }
        PluginAction::Info { id } => {
            let plugin = match load_plugin(&plugins_dir, &id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent plugin info: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let perm_store = PluginPermissionStore::open_default().ok();
            let granted = perm_store
                .as_ref()
                .map(|s| s.effective_scopes(&plugin.manifest))
                .unwrap_or_default();
            let context_doc = plugin
                .manifest
                .context
                .as_deref()
                .and_then(|rel| {
                    workbench_core::plugins::resolve_contained_plugin_path(&plugin.dir, rel).ok()
                })
                .and_then(|path| fs::read_to_string(path).ok());
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "plugin": plugin,
                        "granted_scopes": granted,
                        "context_doc": context_doc,
                    }))
                    .unwrap_or_default()
                );
                return ExitCode::SUCCESS;
            }
            println!(
                "◈ plugin `{}` — {} v{}",
                plugin.manifest.id, plugin.manifest.name, plugin.manifest.version
            );
            if !plugin.manifest.description.trim().is_empty() {
                println!("  description: {}", plugin.manifest.description.trim());
            }
            println!("  dir:         {}", plugin.dir.display());
            if let Some(ref bin) = plugin.manifest.bin {
                println!(
                    "  cli:         anix-agent plugin run {}  ({})",
                    plugin.manifest.id, bin
                );
            }
            if !plugin.manifest.namespaces.is_empty() {
                println!("  namespaces:  {}", plugin.manifest.namespaces.join(", "));
            }
            if !plugin.manifest.provides.is_empty() {
                let caps: Vec<String> = plugin
                    .manifest
                    .provides
                    .iter()
                    .flat_map(|s| s.capabilities.iter().cloned())
                    .collect();
                println!("  provides:    {}", caps.join(", "));
            }
            if !plugin.manifest.permissions.is_empty() {
                let granted_str = if granted.is_empty() {
                    "(none)".to_owned()
                } else {
                    granted.join(", ")
                };
                println!("  granted:     {granted_str}");
            }
            if let Some(doc) = context_doc {
                println!(
                    "\n--- {} ---\n{}",
                    plugin.manifest.context.as_deref().unwrap_or("SKILL.md"),
                    doc.trim()
                );
            }
            ExitCode::SUCCESS
        }
        PluginAction::Install { path, id } => {
            let web_sock = resolve_web_sock(args.socket.as_deref());
            // Stop any already-running service subprocess for this plugin BEFORE overwriting files
            // (crucial on Windows where a running `.exe` holds a filesystem lock).
            let target_id = id.clone().or_else(|| {
                let raw = fs::read_to_string(path.join("manifest.json")).ok()?;
                let val: Value = serde_json::from_str(&raw).ok()?;
                val.get("id")?.as_str().map(str::to_owned)
            });
            if let Some(ref tid) = target_id {
                let _ = local_web_ipc_json(
                    &web_sock,
                    "POST",
                    &format!("/api/plugins/{}/reload", percent_encode_segment(tid)),
                    Some("{}"),
                );
            }
            match install_plugin_dir(&path, &plugins_dir, id.as_deref()) {
                Ok(installed) => {
                    // Notify running daemon + open WebUIs so sidebar refreshes immediately.
                    let _ = local_web_ipc_json(
                        &web_sock,
                        "POST",
                        &format!(
                            "/api/plugins/{}/reload",
                            percent_encode_segment(&installed.manifest.id)
                        ),
                        Some("{}"),
                    );
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "plugin": installed,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "◈ installed plugin `{}` v{} -> {}",
                            installed.manifest.id,
                            installed.manifest.version,
                            installed.dir.display()
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent plugin install: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        PluginAction::Remove { id } => {
            let web_sock = resolve_web_sock(args.socket.as_deref());
            let reload_path = format!("/api/plugins/{}/reload", percent_encode_segment(&id));
            let _ = local_web_ipc_json(&web_sock, "POST", &reload_path, Some("{}"));
            match remove_plugin(&plugins_dir, &id) {
                Ok(true) => {
                    let _ = local_web_ipc_json(&web_sock, "POST", &reload_path, Some("{}"));
                    if as_json {
                        println!("{}", json!({ "ok": true, "removed": true, "id": id }));
                    } else {
                        println!("◈ removed plugin `{id}` (PeerStore data preserved)");
                    }
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!("anix-agent plugin remove: plugin `{id}` is not installed");
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("anix-agent plugin remove: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        PluginAction::Run { id, args: run_args } => {
            let plugin = match load_plugin(&plugins_dir, &id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent plugin run: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let Some(ref bin_rel) = plugin.manifest.bin else {
                eprintln!(
                    "anix-agent plugin run: plugin `{}` does not declare a CLI `bin` in manifest.json",
                    plugin.manifest.id
                );
                return ExitCode::from(2);
            };
            let bin_path = match resolve_contained_plugin_exe(&plugin.dir, bin_rel) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent plugin run: {err}");
                    return ExitCode::FAILURE;
                }
            };

            let agent_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("anix-agent"));
            let host_sock = resolve_host_sock(args.socket.as_deref());
            let store_dir = PeerStore::open_default()
                .map(|s| s.root().to_path_buf())
                .unwrap_or_else(|_| plugins_dir.parent().unwrap_or(&plugins_dir).join("store"));

            let mut cmd = build_plugin_command(&bin_path, &run_args);
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .env("ANIX_AGENT_BIN", &agent_bin)
                .env("ANIX_AGENT_SOCKET", &host_sock)
                .env("ANIX_PLUGIN_ID", &plugin.manifest.id)
                .env("ANIX_PLUGIN_DIR", &plugin.dir)
                .env("ANIX_STORE_DIR", &store_dir);

            match cmd.status() {
                Ok(status) => {
                    if status.success() {
                        ExitCode::SUCCESS
                    } else {
                        let code = status.code().unwrap_or(1).clamp(1, 255) as u8;
                        ExitCode::from(code)
                    }
                }
                Err(err) => {
                    eprintln!(
                        "anix-agent plugin run: failed to execute `{}`: {err}",
                        bin_path.display()
                    );
                    ExitCode::FAILURE
                }
            }
        }
        PluginAction::Perms { id } => {
            let plugin = match load_plugin(&plugins_dir, &id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent plugin perms: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let perm_store = match PluginPermissionStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent plugin perms: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let granted = perm_store.effective_scopes(&plugin.manifest);
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "plugin_id": plugin.manifest.id,
                        "permissions": plugin.manifest.permissions,
                        "granted_scopes": granted,
                        "store_path": perm_store.path().display().to_string(),
                    }))
                    .unwrap_or_default()
                );
                return ExitCode::SUCCESS;
            }
            println!(
                "◈ Plugin permissions for `{}` ({})",
                plugin.manifest.id,
                perm_store.path().display()
            );
            if plugin.manifest.permissions.is_empty() {
                println!("  (plugin declares no permission scopes)");
                return ExitCode::SUCCESS;
            }
            for p in &plugin.manifest.permissions {
                let state = if granted.iter().any(|g| g == &p.scope) {
                    "GRANTED"
                } else {
                    "denied "
                };
                let access = match p.access {
                    PluginAccessLevel::Read => "read ",
                    PluginAccessLevel::Write => "write",
                };
                println!(
                    "  [{state}] {:<12} ({access})  {} — {}",
                    p.scope, p.label, p.description
                );
            }
            ExitCode::SUCCESS
        }
        PluginAction::Grant { id, scope } => {
            let plugin = match load_plugin(&plugins_dir, &id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent plugin grant: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let perm_store = match PluginPermissionStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent plugin grant: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match perm_store.grant_scope(&plugin.manifest, &scope) {
                Ok(granted) => {
                    let web_sock = resolve_web_sock(args.socket.as_deref());
                    let _ = local_web_ipc_json(
                        &web_sock,
                        "POST",
                        &format!(
                            "/api/plugins/{}/reload",
                            percent_encode_segment(&plugin.manifest.id)
                        ),
                        Some("{}"),
                    );
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "plugin_id": plugin.manifest.id,
                                "granted_scopes": granted,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "◈ granted `{scope}` for plugin `{}` -> active scopes: [{}]",
                            plugin.manifest.id,
                            granted.join(", ")
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent plugin grant: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        PluginAction::Revoke { id, scope } => {
            let plugin = match load_plugin(&plugins_dir, &id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("anix-agent plugin revoke: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let perm_store = match PluginPermissionStore::open_default() {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("anix-agent plugin revoke: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match perm_store.revoke_scope(&plugin.manifest, &scope) {
                Ok(granted) => {
                    let web_sock = resolve_web_sock(args.socket.as_deref());
                    let _ = local_web_ipc_json(
                        &web_sock,
                        "POST",
                        &format!(
                            "/api/plugins/{}/reload",
                            percent_encode_segment(&plugin.manifest.id)
                        ),
                        Some("{}"),
                    );
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "plugin_id": plugin.manifest.id,
                                "granted_scopes": granted,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "◈ revoked `{scope}` for plugin `{}` -> active scopes: [{}]",
                            plugin.manifest.id,
                            granted.join(", ")
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("anix-agent plugin revoke: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn shebang_parser_extracts_env_and_direct_interpreters() {
        let dir = std::env::temp_dir().join(format!("anix-shebang-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();

        let py = dir.join("script_py");
        fs::write(&py, "#!/usr/bin/env python3\nprint('hi')\n").unwrap();
        let (interp, extra) = parse_shebang_interpreter(&py).unwrap();
        #[cfg(windows)]
        assert_eq!(interp, "python");
        #[cfg(not(windows))]
        assert_eq!(interp, "python3");
        assert!(extra.is_empty());

        let sh = dir.join("script_sh");
        fs::write(&sh, "#!/bin/sh -e\necho hi\n").unwrap();
        let (sh_interp, sh_extra) = parse_shebang_interpreter(&sh).unwrap();
        assert_eq!(sh_interp, "sh");
        assert_eq!(sh_extra, vec!["-e".to_owned()]);

        let _ = fs::remove_dir_all(dir);

        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\demo\bin\board")),
            PathBuf::from(r"C:\Users\demo\bin\board")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\board")),
            PathBuf::from(r"\\server\share\board")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new("/usr/local/bin/board")),
            PathBuf::from("/usr/local/bin/board")
        );
    }
}
