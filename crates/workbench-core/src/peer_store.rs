//! Peer-equal, offline-first, LWW-Element-Map synced store for Anix (`PeerStore`).
//!
//! Design principles:
//! - **Zero master node**: every Hive peer owns its full local copy on disk and reads/writes
//!   offline with zero network dependency.
//! - **Opt-in per-namespace Hive sync**: `policy.json` declares which namespaces participate in
//!   peer-equal anti-entropy reconciliation (e.g. `["tech_tree"]`, optionally `"memory"`, etc.).
//! - **Deterministic 4-line CRDT merge**: every record carries `(ts_ms, origin_node)` total order
//!   plus a `deleted` tombstone. Merging any set of records in any order converges to the exact
//!   same state on every peer (commutative, associative, idempotent).
//! - **Human-readable local storage**: clean JSON files under `${XDG_DATA_HOME}/anix-agent/store/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use workbench_proto::{ensure_dir_0700, write_file_atomic_0600, xdg_data_root};

/// Maximum records accepted in a single namespace file (guards memory & wire budgets).
pub const MAX_RECORDS_PER_NAMESPACE: usize = 10_000;

/// Default built-in namespaces enabled for peer-equal Hive sync across all nodes
/// (auto-enabled on both new and upgraded nodes unless explicitly opted out).
pub const DEFAULT_SYNC_NAMESPACES: &[&str] = &["ui_prefs"];

fn is_false(v: &bool) -> bool {
    !*v
}

/// A single atomic LWW record inside a namespace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreRecord {
    pub ns: String,
    pub key: String,
    pub ts_ms: u64,
    pub origin_node: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    #[serde(default)]
    pub value: serde_json::Value,
}

impl StoreRecord {
    fn version_key(&self) -> (u64, &str) {
        (self.ts_ms, self.origin_node.as_str())
    }
}

/// Per-node declarative sync policy persisted in `store/policy.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerStorePolicy {
    /// Namespaces opted into peer-equal Hive anti-entropy synchronization.
    pub sync_namespaces: Vec<String>,
    /// Built-in default namespaces explicitly opted out by the user on this node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_default_sync_namespaces: Vec<String>,
}

impl Default for PeerStorePolicy {
    fn default() -> Self {
        let mut pol = Self {
            sync_namespaces: DEFAULT_SYNC_NAMESPACES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            disabled_default_sync_namespaces: Vec::new(),
        };
        pol.normalize();
        pol
    }
}

impl PeerStorePolicy {
    fn is_default_sync_namespace(ns: &str) -> bool {
        DEFAULT_SYNC_NAMESPACES.contains(&ns)
    }

    /// Build a policy from an explicit full replacement list (e.g. `PUT /api/store/policy` with
    /// `sync_namespaces`), recording any omitted built-in defaults as explicitly disabled.
    pub fn from_explicit_list(sync_namespaces: Vec<String>) -> Self {
        let normalized_input: BTreeSet<String> = sync_namespaces
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| validate_namespace(s).is_ok())
            .collect();
        let disabled_default_sync_namespaces = DEFAULT_SYNC_NAMESPACES
            .iter()
            .filter(|ns| !normalized_input.contains(**ns))
            .map(|ns| (*ns).to_owned())
            .collect();
        let mut pol = Self {
            sync_namespaces: normalized_input.into_iter().collect(),
            disabled_default_sync_namespaces,
        };
        pol.normalize();
        pol
    }

    pub fn normalize(&mut self) {
        let disabled: BTreeSet<String> = self
            .disabled_default_sync_namespaces
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| Self::is_default_sync_namespace(s))
            .collect();
        self.disabled_default_sync_namespaces = disabled.iter().cloned().collect();

        let mut valid: BTreeSet<String> = self
            .sync_namespaces
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| validate_namespace(s).is_ok())
            .collect();
        for &default_ns in DEFAULT_SYNC_NAMESPACES {
            if !disabled.contains(default_ns) {
                valid.insert(default_ns.to_owned());
            }
        }
        self.sync_namespaces = valid.into_iter().collect();
    }

    pub fn is_synced(&self, ns: &str) -> bool {
        let lower = ns.trim().to_ascii_lowercase();
        self.sync_namespaces.iter().any(|x| x == &lower)
    }

    pub fn set_synced(&mut self, ns: &str, enabled: bool) -> Result<(), String> {
        let clean = validate_namespace(ns)?;
        if enabled {
            self.disabled_default_sync_namespaces
                .retain(|x| x != &clean);
            if !self.sync_namespaces.iter().any(|x| x == &clean) {
                self.sync_namespaces.push(clean);
            }
        } else {
            self.sync_namespaces.retain(|x| x != &clean);
            if Self::is_default_sync_namespace(&clean)
                && !self
                    .disabled_default_sync_namespaces
                    .iter()
                    .any(|x| x == &clean)
            {
                self.disabled_default_sync_namespaces.push(clean);
            }
        }
        self.normalize();
        Ok(())
    }
}

/// Lightweight anti-entropy digest for a single namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceDigest {
    pub ns: String,
    pub total_count: usize,
    pub live_count: usize,
    pub max_ts_ms: u64,
    pub checksum: String,
}

/// User-facing summary of a namespace including sync status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceSummary {
    pub ns: String,
    pub live_count: usize,
    pub total_count: usize,
    pub max_ts_ms: u64,
    pub checksum: String,
    pub sync_enabled: bool,
}

/// Result returned by [`PeerStore::merge_records`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub ns: String,
    pub applied: usize,
    pub skipped: usize,
    pub total_count: usize,
    pub checksum: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct NamespaceFile {
    version: u8,
    records: BTreeMap<String, StoreRecord>,
}

/// Validate and canonicalize a store namespace (`[a-z0-9._-]{1,64}`).
pub fn validate_namespace(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 64 {
        return Err("namespace must be 1..=64 characters".to_owned());
    }
    if clean.contains("..") || clean.starts_with('.') || clean.ends_with('.') {
        return Err(format!("invalid namespace `{raw}`"));
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(format!("namespace `{raw}` may only contain [a-z0-9._-]"));
    }
    Ok(clean)
}

/// Validate a record key (`1..=160` printable chars, no `..` path traversal, no leading/trailing `/`).
pub fn validate_record_key(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty() || clean.len() > 160 {
        return Err("record key must be 1..=160 characters".to_owned());
    }
    if clean.starts_with('/')
        || clean.ends_with('/')
        || clean.contains("..")
        || clean.contains('\\')
        || clean.chars().any(|c| c.is_control())
    {
        return Err(format!("invalid record key `{raw}`"));
    }
    Ok(clean.to_owned())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Deterministic 64-bit FNV-1a checksum over sorted `(key, ts_ms, origin_node, deleted)` metadata.
fn compute_checksum(records: &BTreeMap<String, StoreRecord>) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    for (k, rec) in records {
        mix(k.as_bytes());
        mix(&rec.ts_ms.to_be_bytes());
        mix(rec.origin_node.as_bytes());
        mix(&[u8::from(rec.deleted)]);
    }
    format!("{hash:016x}")
}

/// Local-first Peer-Equal Synced Store backed by atomic JSON files.
#[derive(Debug, Clone)]
pub struct PeerStore {
    root: PathBuf,
}

impl PeerStore {
    pub fn open(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn open_default() -> Result<Self, String> {
        let data = xdg_data_root().ok_or_else(|| "cannot resolve XDG data directory".to_owned())?;
        Ok(Self::open(data.join("anix-agent").join("store")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn policy_path(&self) -> PathBuf {
        self.root.join("policy.json")
    }

    fn ns_dir(&self) -> PathBuf {
        self.root.join("ns")
    }

    fn ns_path(&self, ns: &str) -> PathBuf {
        self.ns_dir().join(format!("{ns}.json"))
    }

    pub fn load_policy(&self) -> PeerStorePolicy {
        let Ok(raw) = fs::read_to_string(self.policy_path()) else {
            return PeerStorePolicy::default();
        };
        let mut pol: PeerStorePolicy = serde_json::from_str(&raw).unwrap_or_default();
        pol.normalize();
        pol
    }

    pub fn save_policy(&self, policy: &PeerStorePolicy) -> Result<PeerStorePolicy, String> {
        let mut normalized = policy.clone();
        normalized.normalize();
        let _ = ensure_dir_0700(&self.root);
        let bytes = serde_json::to_vec_pretty(&normalized)
            .map_err(|e| format!("encode store policy: {e}"))?;
        write_file_atomic_0600(&self.policy_path(), &bytes)
            .map_err(|e| format!("write store policy: {e}"))?;
        Ok(normalized)
    }

    fn load_ns_file(&self, ns: &str) -> NamespaceFile {
        let Ok(raw) = fs::read_to_string(self.ns_path(ns)) else {
            return NamespaceFile {
                version: 1,
                records: BTreeMap::new(),
            };
        };
        serde_json::from_str(&raw).unwrap_or_else(|_| NamespaceFile {
            version: 1,
            records: BTreeMap::new(),
        })
    }

    fn save_ns_file(&self, ns: &str, file: &NamespaceFile) -> Result<(), String> {
        let _ = ensure_dir_0700(&self.ns_dir());
        let bytes = serde_json::to_vec_pretty(file)
            .map_err(|e| format!("encode store namespace `{ns}`: {e}"))?;
        write_file_atomic_0600(&self.ns_path(ns), &bytes)
            .map_err(|e| format!("write store namespace `{ns}`: {e}"))
    }

    fn build_digest(ns: &str, records: &BTreeMap<String, StoreRecord>) -> NamespaceDigest {
        let total_count = records.len();
        let live_count = records.values().filter(|r| !r.deleted).count();
        let max_ts_ms = records.values().map(|r| r.ts_ms).max().unwrap_or(0);
        let checksum = compute_checksum(records);
        NamespaceDigest {
            ns: ns.to_owned(),
            total_count,
            live_count,
            max_ts_ms,
            checksum,
        }
    }

    pub fn digest_for(&self, ns: &str) -> Result<NamespaceDigest, String> {
        let clean = validate_namespace(ns)?;
        let file = self.load_ns_file(&clean);
        Ok(Self::build_digest(&clean, &file.records))
    }

    /// Return anti-entropy digests strictly for namespaces opted into `sync_namespaces`.
    pub fn sync_digests(&self) -> Vec<NamespaceDigest> {
        let policy = self.load_policy();
        let mut out = Vec::with_capacity(policy.sync_namespaces.len());
        for ns in &policy.sync_namespaces {
            if let Ok(d) = self.digest_for(ns) {
                out.push(d);
            }
        }
        out
    }

    /// List all local namespaces (on-disk + configured in sync policy).
    pub fn list_namespaces(&self) -> Vec<NamespaceSummary> {
        let policy = self.load_policy();
        let mut names: BTreeSet<String> = policy.sync_namespaces.iter().cloned().collect();
        if let Ok(rd) = fs::read_dir(self.ns_dir()) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json")
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && let Ok(valid) = validate_namespace(stem)
                {
                    names.insert(valid);
                }
            }
        }
        names
            .into_iter()
            .map(|ns| {
                let file = self.load_ns_file(&ns);
                let digest = Self::build_digest(&ns, &file.records);
                NamespaceSummary {
                    sync_enabled: policy.is_synced(&ns),
                    ns,
                    live_count: digest.live_count,
                    total_count: digest.total_count,
                    max_ts_ms: digest.max_ts_ms,
                    checksum: digest.checksum,
                }
            })
            .collect()
    }

    pub fn list_records(
        &self,
        ns: &str,
        include_deleted: bool,
        prefix: Option<&str>,
    ) -> Result<Vec<StoreRecord>, String> {
        let clean = validate_namespace(ns)?;
        let file = self.load_ns_file(&clean);
        let pfx = prefix.map(str::trim).filter(|s| !s.is_empty());
        let mut out: Vec<StoreRecord> = file
            .records
            .into_values()
            .filter(|r| include_deleted || !r.deleted)
            .filter(|r| pfx.is_none_or(|p| r.key.starts_with(p)))
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    pub fn get_record(&self, ns: &str, key: &str) -> Result<Option<StoreRecord>, String> {
        let clean_ns = validate_namespace(ns)?;
        let clean_key = validate_record_key(key)?;
        let file = self.load_ns_file(&clean_ns);
        Ok(file.records.get(&clean_key).filter(|r| !r.deleted).cloned())
    }

    pub fn put_record(
        &self,
        ns: &str,
        key: &str,
        origin_node: &str,
        value: serde_json::Value,
    ) -> Result<StoreRecord, String> {
        let clean_ns = validate_namespace(ns)?;
        let clean_key = validate_record_key(key)?;
        let origin = if origin_node.trim().is_empty() {
            "local"
        } else {
            origin_node.trim()
        };
        let mut file = self.load_ns_file(&clean_ns);
        if !file.records.contains_key(&clean_key) && file.records.len() >= MAX_RECORDS_PER_NAMESPACE
        {
            return Err(format!(
                "namespace `{clean_ns}` reached max capacity ({MAX_RECORDS_PER_NAMESPACE} records)"
            ));
        }
        let existing_ts = file.records.get(&clean_key).map(|r| r.ts_ms).unwrap_or(0);
        let ts_ms = now_unix_ms().max(existing_ts.saturating_add(1));
        let rec = StoreRecord {
            ns: clean_ns.clone(),
            key: clean_key.clone(),
            ts_ms,
            origin_node: origin.to_owned(),
            deleted: false,
            value,
        };
        file.version = 1;
        file.records.insert(clean_key, rec.clone());
        self.save_ns_file(&clean_ns, &file)?;
        Ok(rec)
    }

    pub fn delete_record(
        &self,
        ns: &str,
        key: &str,
        origin_node: &str,
    ) -> Result<StoreRecord, String> {
        let clean_ns = validate_namespace(ns)?;
        let clean_key = validate_record_key(key)?;
        let origin = if origin_node.trim().is_empty() {
            "local"
        } else {
            origin_node.trim()
        };
        let mut file = self.load_ns_file(&clean_ns);
        let existing_ts = file.records.get(&clean_key).map(|r| r.ts_ms).unwrap_or(0);
        let ts_ms = now_unix_ms().max(existing_ts.saturating_add(1));
        let rec = StoreRecord {
            ns: clean_ns.clone(),
            key: clean_key.clone(),
            ts_ms,
            origin_node: origin.to_owned(),
            deleted: true,
            value: serde_json::Value::Null,
        };
        file.version = 1;
        file.records.insert(clean_key, rec.clone());
        self.save_ns_file(&clean_ns, &file)?;
        Ok(rec)
    }

    /// Merge incoming peer records into `ns` using strict LWW `(ts_ms, origin_node)` total order.
    pub fn merge_records(
        &self,
        ns: &str,
        incoming: &[StoreRecord],
    ) -> Result<MergeOutcome, String> {
        self.merge_records_returning_applied(ns, incoming)
            .map(|(outcome, _)| outcome)
    }

    /// Merge incoming peer records using deterministic LWW ordering and also return the exact
    /// subset of normalized records that won LWW and updated local state.
    pub fn merge_records_returning_applied(
        &self,
        ns: &str,
        incoming: &[StoreRecord],
    ) -> Result<(MergeOutcome, Vec<StoreRecord>), String> {
        let clean_ns = validate_namespace(ns)?;
        let mut file = self.load_ns_file(&clean_ns);
        let mut applied_records = Vec::new();
        let mut skipped = 0usize;

        for rec in incoming {
            if validate_namespace(&rec.ns).ok().as_deref() != Some(clean_ns.as_str()) {
                skipped += 1;
                continue;
            }
            let Ok(clean_key) = validate_record_key(&rec.key) else {
                skipped += 1;
                continue;
            };
            let should_apply = match file.records.get(&clean_key) {
                None => file.records.len() < MAX_RECORDS_PER_NAMESPACE,
                Some(local) => rec.version_key() > local.version_key(),
            };
            if should_apply {
                let mut normalized = rec.clone();
                normalized.ns = clean_ns.clone();
                normalized.key = clean_key.clone();
                file.records.insert(clean_key, normalized.clone());
                applied_records.push(normalized);
            } else {
                skipped += 1;
            }
        }

        let applied = applied_records.len();
        if applied > 0 {
            file.version = 1;
            self.save_ns_file(&clean_ns, &file)?;
        }
        let digest = Self::build_digest(&clean_ns, &file.records);
        Ok((
            MergeOutcome {
                ns: clean_ns,
                applied,
                skipped,
                total_count: digest.total_count,
                checksum: digest.checksum,
            },
            applied_records,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn temp_store() -> (PathBuf, PeerStore) {
        let dir = std::env::temp_dir().join(format!("anix-peer-store-{}", Uuid::new_v4().simple()));
        let store = PeerStore::open(dir.clone());
        (dir, store)
    }

    #[test]
    fn peer_equal_lww_merge_is_commutative_idempotent_and_detects_checksum_divergence() {
        let (d1, mac) = temp_store();
        let (d2, win) = temp_store();
        let (d3, cdn) = temp_store();

        // Mac lights up live-ui (ts=200), Windows independently lights up axen (ts=150).
        let r_mac = StoreRecord {
            ns: "tech_tree".into(),
            key: "node/anix/live-ui".into(),
            ts_ms: 200,
            origin_node: "luthicszhao-mb3".into(),
            deleted: false,
            value: json!({ "title": "Live UI v3", "status": "done" }),
        };
        let r_win = StoreRecord {
            ns: "tech_tree".into(),
            key: "node/axen/core".into(),
            ts_ms: 150,
            origin_node: "luthics-yii".into(),
            deleted: false,
            value: json!({ "title": "Axen Core", "status": "done" }),
        };

        mac.merge_records("tech_tree", std::slice::from_ref(&r_mac))
            .unwrap();
        win.merge_records("tech_tree", std::slice::from_ref(&r_win))
            .unwrap();

        // Even though Mac's max_ts_ms (200) > Windows's (150), checksums differ -> anti-entropy triggers!
        let dig_mac = mac.digest_for("tech_tree").unwrap();
        let dig_win = win.digest_for("tech_tree").unwrap();
        assert_ne!(dig_mac.checksum, dig_win.checksum);

        // Merge in opposite orders onto Mac, Windows, and CDN -> identical checksum & records.
        let win_all = win.list_records("tech_tree", true, None).unwrap();
        let mac_all = mac.list_records("tech_tree", true, None).unwrap();
        mac.merge_records("tech_tree", &win_all).unwrap();
        win.merge_records("tech_tree", &mac_all).unwrap();
        cdn.merge_records("tech_tree", &[r_win.clone(), r_mac.clone()])
            .unwrap();

        assert_eq!(
            mac.digest_for("tech_tree").unwrap().checksum,
            win.digest_for("tech_tree").unwrap().checksum
        );
        assert_eq!(
            mac.digest_for("tech_tree").unwrap().checksum,
            cdn.digest_for("tech_tree").unwrap().checksum
        );

        // Idempotent repeat merge changes 0 records.
        let again = cdn.merge_records("tech_tree", &[r_mac, r_win]).unwrap();
        assert_eq!(again.applied, 0);
        assert_eq!(again.skipped, 2);

        let _ = fs::remove_dir_all(d1);
        let _ = fs::remove_dir_all(d2);
        let _ = fs::remove_dir_all(d3);
    }

    #[test]
    fn tie_breaker_tombstones_and_policy_validation_work() {
        let (dir, store) = temp_store();

        // Identical ts_ms tie-breaks deterministically by origin_node ("luthicszhao-mb3" > "cdn-01").
        let a = StoreRecord {
            ns: "tech_tree".into(),
            key: "node/anix/x".into(),
            ts_ms: 500,
            origin_node: "cdn-01".into(),
            deleted: false,
            value: json!({ "status": "in_progress" }),
        };
        let b = StoreRecord {
            ns: "tech_tree".into(),
            key: "node/anix/x".into(),
            ts_ms: 500,
            origin_node: "luthicszhao-mb3".into(),
            deleted: false,
            value: json!({ "status": "done" }),
        };
        store.merge_records("tech_tree", &[b.clone(), a]).unwrap();
        assert_eq!(
            store
                .get_record("tech_tree", "node/anix/x")
                .unwrap()
                .unwrap()
                .value["status"],
            "done"
        );

        // Delete creates monotonic tombstone that hides record from live listing.
        let del = store
            .delete_record("tech_tree", "node/anix/x", "cdn-01")
            .unwrap();
        assert!(del.deleted);
        assert!(
            store
                .get_record("tech_tree", "node/anix/x")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.list_records("tech_tree", false, None).unwrap().len(),
            0
        );
        assert_eq!(
            store.list_records("tech_tree", true, None).unwrap().len(),
            1
        );

        // Older non-deleted write cannot resurrect a newer tombstone.
        let stale = store.merge_records("tech_tree", &[b]).unwrap();
        assert_eq!(stale.applied, 0);

        // Built-in `ui_prefs` syncs by default; custom namespaces remain explicit opt-in.
        let mut pol = store.load_policy();
        assert!(pol.is_synced("ui_prefs"));
        assert!(!pol.is_synced("tech_tree"));
        pol.set_synced("tech_tree", true).unwrap();
        pol.set_synced("memory", true).unwrap();
        pol.set_synced("tech_tree", false).unwrap();
        store.save_policy(&pol).unwrap();
        let reloaded = store.load_policy();
        assert!(reloaded.is_synced("ui_prefs"));
        assert!(!reloaded.is_synced("tech_tree"));
        assert!(reloaded.is_synced("memory"));

        // Explicit opt-out of built-in `ui_prefs` persists cleanly across reload.
        let mut opted_out = reloaded.clone();
        opted_out.set_synced("ui_prefs", false).unwrap();
        store.save_policy(&opted_out).unwrap();
        assert!(!store.load_policy().is_synced("ui_prefs"));

        // Legacy `policy.json` from older versions (without `disabled_default_sync_namespaces`)
        // automatically enables `ui_prefs` on load while keeping existing opt-ins.
        write_file_atomic_0600(
            &store.policy_path(),
            br#"{"sync_namespaces":["board"]}"#,
        )
        .unwrap();
        let migrated = store.load_policy();
        assert!(migrated.is_synced("board"));
        assert!(migrated.is_synced("ui_prefs"));
        assert!(store.sync_digests().iter().any(|d| d.ns == "ui_prefs"));

        // Invalid namespaces/keys rejected.
        assert!(validate_namespace("../evil").is_err());
        assert!(validate_record_key("/leading/slash").is_err());

        let _ = fs::remove_dir_all(dir);
    }
}
