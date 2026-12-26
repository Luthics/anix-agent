//! Local POSIX Plugin -> Hive Capability & Label Bridge.
//!
//! Evaluates `manifest.provides` across installed plugins under `${XDG_DATA_HOME}/anix-agent/plugins`,
//! enforces host-local `PluginPermissionStore` grants (fail-closed), runs optional bounded TTL
//! health/metadata probes, and publishes active capabilities + labels into the embedded
//! `anix-hive` gateway (`MeshSharedState::update_dynamic_provides`).
//!
//! Zero busy-polling: when no permitted plugin declares a `probe`, the background thread sleeps
//! quietly until woken by plugin install/remove/reload or local permission changes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anix_hive::{MeshSharedState, encode_cap_provider_label};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use workbench_core::plugins::{
    InstalledPlugin, MAX_PLUGIN_PROVIDED_CAPS, MAX_PLUGIN_PROVIDED_LABELS, PluginPermissionStore,
    PluginProbeSpec, discover_plugins, resolve_contained_plugin_exe, validate_plugin_capability,
    validate_plugin_label,
};

use crate::store_cli::build_plugin_command;

const MAX_PROBE_IO_BYTES: usize = 64 * 1024;

/// Per-plugin live capability advertisement status exposed via `GET /api/plugins`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginProvidesStatus {
    /// Active capabilities currently advertised into Hive for this plugin.
    pub advertised_capabilities: Vec<String>,
    /// Active user-visible labels currently contributed into Hive for this plugin.
    pub advertised_labels: BTreeMap<String, String>,
    /// `true` when all locally permitted `provides` entries passed health checks.
    pub healthy: bool,
    /// Human-readable explanations when any `provides` entry is withheld (unpermitted or unhealthy).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone)]
struct ProbeOutcome {
    healthy: bool,
    capabilities: Vec<String>,
    labels: BTreeMap<String, String>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedProbe {
    ran_at: Instant,
    ttl: Duration,
    fingerprint: (Option<u128>, u64),
    outcome: ProbeOutcome,
}

type PublishedProvides = (Vec<String>, BTreeMap<String, String>);

/// Coordinates local plugin capability evaluation, TTL-cached probes, and live Hive publishing.
#[derive(Debug)]
pub struct PluginCapabilitySync {
    plugins_dir: PathBuf,
    perms_path: PathBuf,
    store_dir: PathBuf,
    host_sock: Option<PathBuf>,
    mesh_shared: Option<Arc<MeshSharedState>>,
    cache: Mutex<HashMap<(String, usize), CachedProbe>>,
    status: RwLock<BTreeMap<String, PluginProvidesStatus>>,
    last_published: Mutex<Option<PublishedProvides>>,
    wake_tx: Mutex<Option<mpsc::Sender<bool>>>,
}

impl PluginCapabilitySync {
    pub fn new(
        plugins_dir: PathBuf,
        perms_path: PathBuf,
        store_dir: PathBuf,
        host_sock: Option<PathBuf>,
        mesh_shared: Option<Arc<MeshSharedState>>,
    ) -> Self {
        Self {
            plugins_dir,
            perms_path,
            store_dir,
            host_sock,
            mesh_shared,
            cache: Mutex::new(HashMap::new()),
            status: RwLock::new(BTreeMap::new()),
            last_published: Mutex::new(None),
            wake_tx: Mutex::new(None),
        }
    }

    /// Snapshot of per-plugin advertised capabilities & probe health for `/api/plugins`.
    pub fn status_snapshot(&self) -> BTreeMap<String, PluginProvidesStatus> {
        self.status.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Wake the background sync thread immediately (e.g. after install, remove, reload, or grant/revoke).
    pub fn trigger_refresh(&self, force_reprobe: bool) {
        if let Ok(guard) = self.wake_tx.lock()
            && let Some(ref tx) = *guard
        {
            let _ = tx.send(force_reprobe);
        }
    }

    /// Start the event-driven + TTL-scheduled background sync thread.
    pub fn spawn_background(self: &Arc<Self>, shutdown: Arc<AtomicBool>) -> thread::JoinHandle<()> {
        let (tx, rx) = mpsc::channel::<bool>();
        if let Ok(mut guard) = self.wake_tx.lock() {
            *guard = Some(tx);
        }
        let sync = Arc::clone(self);
        thread::spawn(move || {
            let mut next_due = sync.evaluate_now(true);
            let mut due_at = next_due.map(|d| Instant::now() + d);

            while !shutdown.load(Ordering::Acquire) {
                let wait = match due_at {
                    Some(dl) => dl
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(2)),
                    None => Duration::from_secs(2),
                };
                match rx.recv_timeout(wait) {
                    Ok(mut force) => {
                        // Coalesce burst wakes (e.g. install + permission update back-to-back).
                        while let Ok(more) = rx.try_recv() {
                            force |= more;
                        }
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        next_due = sync.evaluate_now(force);
                        due_at = next_due.map(|d| Instant::now() + d);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(dl) = due_at
                            && Instant::now() >= dl
                        {
                            next_due = sync.evaluate_now(false);
                            due_at = next_due.map(|d| Instant::now() + d);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
    }

    /// Evaluate all installed plugins synchronously, push active capabilities & labels into
    /// `MeshSharedState`, and return the shortest remaining TTL across active probes (if any).
    pub fn evaluate_now(&self, force_reprobe: bool) -> Option<Duration> {
        let plugins = discover_plugins(&self.plugins_dir);
        let perm_store = PluginPermissionStore::open(self.perms_path.clone());

        let active_plugin_ids: BTreeSet<&str> =
            plugins.iter().map(|p| p.manifest.id.as_str()).collect();
        if let Ok(mut cache) = self.cache.lock() {
            cache.retain(|(pid, _), _| active_plugin_ids.contains(pid.as_str()));
        }

        let mut aggregated_caps: BTreeSet<String> = BTreeSet::new();
        let mut aggregated_labels: BTreeMap<String, String> = BTreeMap::new();
        let mut status_map: BTreeMap<String, PluginProvidesStatus> = BTreeMap::new();
        let mut earliest_ttl: Option<Duration> = None;

        for plugin in &plugins {
            if plugin.manifest.provides.is_empty() {
                continue;
            }
            let mut p_caps: BTreeSet<String> = BTreeSet::new();
            let mut p_labels: BTreeMap<String, String> = BTreeMap::new();
            let mut p_reasons: Vec<String> = Vec::new();
            let mut all_healthy = true;
            let provider_kind = plugin.provider_kind();

            for (idx, spec) in plugin.manifest.provides.iter().enumerate() {
                if !perm_store.allows_provides_spec(&plugin.manifest, spec) {
                    all_healthy = false;
                    let reason = match spec.required_scope.as_deref() {
                        Some(sc) if !sc.is_empty() => format!("missing local scope `{sc}`"),
                        _ => "missing local read permission".to_owned(),
                    };
                    if !p_reasons.contains(&reason) {
                        p_reasons.push(reason);
                    }
                    continue;
                }

                let mut entry_caps: Vec<String> = spec.capabilities.clone();
                let mut entry_labels: BTreeMap<String, String> = spec.labels.clone();

                if let Some(ref probe) = spec.probe {
                    let (outcome, remaining) =
                        self.eval_probe_cached(plugin, idx, probe, force_reprobe);
                    earliest_ttl = Some(match earliest_ttl {
                        Some(cur) => cur.min(remaining),
                        None => remaining,
                    });
                    if !outcome.healthy {
                        all_healthy = false;
                        let msg = outcome
                            .error
                            .unwrap_or_else(|| "probe reported unhealthy".to_owned());
                        p_reasons.push(format!("probe unhealthy: {msg}"));
                        continue;
                    }
                    for c in outcome.capabilities {
                        if entry_caps.len() >= MAX_PLUGIN_PROVIDED_CAPS {
                            break;
                        }
                        if !entry_caps.contains(&c) {
                            entry_caps.push(c);
                        }
                    }
                    for (k, v) in outcome.labels {
                        if entry_labels.len() >= MAX_PLUGIN_PROVIDED_LABELS
                            && !entry_labels.contains_key(&k)
                        {
                            break;
                        }
                        entry_labels.insert(k, v);
                    }
                }

                for cap in entry_caps {
                    p_caps.insert(cap.clone());
                    aggregated_caps.insert(cap.clone());
                    let (pk, pv) =
                        encode_cap_provider_label(&cap, provider_kind, &plugin.manifest.id);
                    // First sorted plugin wins deterministically if two plugins share a capability.
                    aggregated_labels.entry(pk).or_insert(pv);
                }
                for (k, v) in entry_labels {
                    p_labels.insert(k.clone(), v.clone());
                    aggregated_labels.entry(k).or_insert(v);
                }
            }

            status_map.insert(
                plugin.manifest.id.clone(),
                PluginProvidesStatus {
                    advertised_capabilities: p_caps.into_iter().collect(),
                    advertised_labels: p_labels,
                    healthy: all_healthy && p_reasons.is_empty(),
                    reasons: p_reasons,
                },
            );
        }

        if let Ok(mut guard) = self.status.write() {
            *guard = status_map;
        }
        let next_payload: (Vec<String>, BTreeMap<String, String>) =
            (aggregated_caps.into_iter().collect(), aggregated_labels);
        let changed = self
            .last_published
            .lock()
            .map(|mut prev| {
                if prev.as_ref() == Some(&next_payload) {
                    false
                } else {
                    *prev = Some(next_payload.clone());
                    true
                }
            })
            .unwrap_or(true);
        if changed && let Some(ref mesh) = self.mesh_shared {
            mesh.update_dynamic_provides(next_payload.0, next_payload.1);
        }

        earliest_ttl
    }

    fn eval_probe_cached(
        &self,
        plugin: &InstalledPlugin,
        entry_idx: usize,
        probe: &PluginProbeSpec,
        force_reprobe: bool,
    ) -> (ProbeOutcome, Duration) {
        let ttl = Duration::from_secs(probe.ttl_secs.clamp(10, 3_600));
        let exe_res = resolve_contained_plugin_exe(&plugin.dir, &probe.cmd);
        let exe_path = match exe_res {
            Ok(p) => p,
            Err(err) => {
                return (
                    ProbeOutcome {
                        healthy: false,
                        capabilities: Vec::new(),
                        labels: BTreeMap::new(),
                        error: Some(err),
                    },
                    ttl,
                );
            }
        };

        let fp = file_fingerprint(&exe_path);
        let key = (plugin.manifest.id.clone(), entry_idx);
        if !force_reprobe
            && let Ok(cache) = self.cache.lock()
            && let Some(cached) = cache.get(&key)
            && cached.fingerprint == fp
            && cached.ttl == ttl
        {
            let elapsed = cached.ran_at.elapsed();
            if elapsed < cached.ttl {
                let remaining = cached
                    .ttl
                    .saturating_sub(elapsed)
                    .max(Duration::from_secs(1));
                return (cached.outcome.clone(), remaining);
            }
        }

        let outcome = run_probe_bounded(
            plugin,
            &exe_path,
            probe,
            &self.store_dir,
            self.host_sock.as_deref(),
        );
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(
                key,
                CachedProbe {
                    ran_at: Instant::now(),
                    ttl,
                    fingerprint: fp,
                    outcome: outcome.clone(),
                },
            );
        }
        (outcome, ttl)
    }
}

fn file_fingerprint(path: &Path) -> (Option<u128>, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (None, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    (mtime, meta.len())
}

fn read_capped<R: std::io::Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = (&mut reader).take((MAX_PROBE_IO_BYTES + 1) as u64);
        let _ = limited.read_to_end(&mut buf);
        // Drain any remaining bytes silently so child never blocks on a full pipe before exit.
        let mut sink = [0u8; 4096];
        while let Ok(n) = reader.read(&mut sink) {
            if n == 0 {
                break;
            }
        }
        if buf.len() > MAX_PROBE_IO_BYTES {
            buf.truncate(MAX_PROBE_IO_BYTES);
        }
        buf
    })
}

fn run_probe_bounded(
    plugin: &InstalledPlugin,
    exe_path: &Path,
    probe: &PluginProbeSpec,
    store_dir: &Path,
    host_sock: Option<&Path>,
) -> ProbeOutcome {
    let mut cmd = build_plugin_command(exe_path, &probe.args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("ANIX_PLUGIN_ID", &plugin.manifest.id)
        .env("ANIX_PLUGIN_DIR", &plugin.dir)
        .env("ANIX_STORE_DIR", store_dir);
    if let Some(sock) = host_sock {
        cmd.env("ANIX_AGENT_SOCKET", sock);
    }
    if let Ok(agent_bin) = std::env::current_exe() {
        cmd.env("ANIX_AGENT_BIN", agent_bin);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return ProbeOutcome {
                healthy: false,
                capabilities: Vec::new(),
                labels: BTreeMap::new(),
                error: Some(format!("spawn probe `{}`: {err}", probe.cmd)),
            };
        }
    };

    let stdout_handle = child.stdout.take().map(read_capped);
    let stderr_handle = child.stderr.take().map(read_capped);
    let timeout = Duration::from_millis(probe.timeout_ms.clamp(500, 30_000));
    let started = Instant::now();

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    workbench_proto::os_proc::kill_pid_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("probe timed out after {}ms", timeout.as_millis()));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => break Err(format!("wait probe: {err}")),
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let status = match status {
        Ok(st) => st,
        Err(err) => {
            return ProbeOutcome {
                healthy: false,
                capabilities: Vec::new(),
                labels: BTreeMap::new(),
                error: Some(err),
            };
        }
    };

    if !status.success() {
        let stderr_line = String::from_utf8_lossy(&stderr_bytes)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned);
        let msg = stderr_line.unwrap_or_else(|| {
            format!(
                "exit code {}",
                status
                    .code()
                    .map_or_else(|| "signal".to_owned(), |c| c.to_string())
            )
        });
        return ProbeOutcome {
            healthy: false,
            capabilities: Vec::new(),
            labels: BTreeMap::new(),
            error: Some(msg),
        };
    }

    parse_probe_stdout(&String::from_utf8_lossy(&stdout_bytes))
}

fn parse_probe_stdout(raw: &str) -> ProbeOutcome {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return ProbeOutcome {
            healthy: true,
            capabilities: Vec::new(),
            labels: BTreeMap::new(),
            error: None,
        };
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return ProbeOutcome {
            healthy: true,
            capabilities: Vec::new(),
            labels: BTreeMap::new(),
            error: None,
        };
    };

    if map.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = map
            .get("error")
            .or_else(|| map.get("reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("probe reported ok=false")
            .to_owned();
        return ProbeOutcome {
            healthy: false,
            capabilities: Vec::new(),
            labels: BTreeMap::new(),
            error: Some(msg),
        };
    }

    let mut caps = Vec::new();
    if let Some(arr) = map.get("capabilities").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str()
                && let Ok(valid) = validate_plugin_capability(s)
                && !caps.contains(&valid)
            {
                caps.push(valid);
                if caps.len() >= MAX_PLUGIN_PROVIDED_CAPS {
                    break;
                }
            }
        }
    }

    let mut labels = BTreeMap::new();
    if let Some(obj) = map.get("labels").and_then(Value::as_object) {
        for (k, v) in obj {
            let val_str = match v {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if let Ok((vk, vv)) = validate_plugin_label(k, &val_str) {
                labels.insert(vk, vv);
                if labels.len() >= MAX_PLUGIN_PROVIDED_LABELS {
                    break;
                }
            }
        }
    }

    ProbeOutcome {
        healthy: true,
        capabilities: caps,
        labels,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anix_hive::{CapabilityQuery, DaemonConfig, HiveGateway, find_in_topology};
    use uuid::Uuid;

    #[test]
    fn probe_sync_gates_on_permissions_and_dynamic_probe_health() {
        let root =
            std::env::temp_dir().join(format!("anix-plugin-caps-sync-{}", Uuid::new_v4().simple()));
        let plugins_dir = root.join("plugins");
        let perms_path = root.join("plugin-permissions.json");
        let store_dir = root.join("store");
        let inbox_dir = root.join("inbox");
        let flag_file = root.join("healthy.flag");

        let plugin_dir = plugins_dir.join("net-proxy");
        fs::create_dir_all(plugin_dir.join("bin")).unwrap();
        fs::write(plugin_dir.join("bin/svc"), "#!/bin/sh\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let probe_script = format!(
                "#!/bin/sh\nif [ -f \"{}\" ]; then\n  echo '{{\"ok\":true,\"labels\":{{\"egress\":\"global\",\"os\":\"spoof\"}}}}'\n  exit 0\nelse\n  echo 'proxy down' >&2\n  exit 1\nfi\n",
                flag_file.display()
            );
            fs::write(plugin_dir.join("bin/probe"), probe_script).unwrap();
            let _ = fs::set_permissions(
                plugin_dir.join("bin/svc"),
                fs::Permissions::from_mode(0o755),
            );
            let _ = fs::set_permissions(
                plugin_dir.join("bin/probe"),
                fs::Permissions::from_mode(0o755),
            );
        }
        #[cfg(windows)]
        {
            let probe_script = format!(
                "@echo off\r\nif exist \"{}\" (\r\n  echo {{\"ok\":true,\"labels\":{{\"egress\":\"global\",\"os\":\"spoof\"}}}}\r\n  exit /b 0\r\n) else (\r\n  echo proxy down 1>&2\r\n  exit /b 1\r\n)\r\n",
                flag_file.display()
            );
            fs::write(plugin_dir.join("bin/probe.cmd"), probe_script).unwrap();
        }

        let probe_cmd = if cfg!(windows) {
            "bin/probe.cmd"
        } else {
            "bin/probe"
        };
        fs::write(
            plugin_dir.join("manifest.json"),
            format!(
                r#"{{
                  "id": "net-proxy",
                  "name": "Net Proxy",
                  "permissions": [
                    {{ "scope": "egress", "label": "Egress", "access": "write" }}
                  ],
                  "service": {{ "bin": "bin/svc" }},
                  "provides": {{
                    "capabilities": ["proxy.http"],
                    "required_scope": "egress",
                    "probe": {{ "cmd": "{probe_cmd}", "ttl_secs": 30 }}
                  }}
                }}"#
            ),
        )
        .unwrap();

        let mut gw = HiveGateway::open(DaemonConfig {
            node_id: "proxy-host".into(),
            inbox_dir,
            ..Default::default()
        })
        .unwrap();
        let mesh_shared = gw.mesh_shared().unwrap();
        let sync = PluginCapabilitySync::new(
            plugins_dir.clone(),
            perms_path.clone(),
            store_dir,
            None,
            Some(Arc::clone(&mesh_shared)),
        );

        // 1. Before local write scope grant -> NOT advertised.
        assert!(sync.evaluate_now(true).is_none());
        gw.step_once();
        let snap1 = mesh_shared.topology_snapshot();
        assert!(!snap1.capabilities.iter().any(|c| c == "proxy.http"));
        assert!(!sync.status_snapshot()["net-proxy"].healthy);

        // 2. Grant `egress` locally, but probe flag missing -> unhealthy -> still NOT advertised.
        let installed = workbench_core::plugins::load_plugin(&plugins_dir, "net-proxy").unwrap();
        PluginPermissionStore::open(perms_path.clone())
            .grant_scope(&installed.manifest, "egress")
            .unwrap();
        assert!(sync.evaluate_now(true).is_some());
        gw.step_once();
        let snap2 = mesh_shared.topology_snapshot();
        assert!(!snap2.capabilities.iter().any(|c| c == "proxy.http"));
        assert!(
            sync.status_snapshot()["net-proxy"]
                .reasons
                .iter()
                .any(|r| r.contains("proxy down"))
        );

        // 3. Probe becomes healthy -> advertises `proxy.http` + `egress=global` + service path,
        //    and rejects spoofed `os` label!
        fs::write(&flag_file, "ok").unwrap();
        assert!(sync.evaluate_now(true).is_some());
        gw.step_once();
        let snap3 = mesh_shared.topology_snapshot();
        let hits = find_in_topology(
            &snap3,
            &CapabilityQuery {
                capability: Some("proxy.http".into()),
                labels: BTreeMap::from([("egress".into(), "global".into())]),
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].plugin_id.as_deref(), Some("net-proxy"));
        assert_eq!(
            hits[0].service_path.as_deref(),
            Some("/api/plugins/net-proxy/service")
        );
        assert_ne!(hits[0].os, "spoof");
        assert!(sync.status_snapshot()["net-proxy"].healthy);

        // 4. Revoke scope -> immediately withdrawn from Hive.
        PluginPermissionStore::open(perms_path)
            .revoke_scope(&installed.manifest, "egress")
            .unwrap();
        assert!(sync.evaluate_now(true).is_none());
        gw.step_once();
        let snap4 = mesh_shared.topology_snapshot();
        assert!(!snap4.capabilities.iter().any(|c| c == "proxy.http"));

        let _ = fs::remove_dir_all(&root);
    }
}
