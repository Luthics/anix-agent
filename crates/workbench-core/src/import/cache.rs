//! Persistent + in-memory `(path, size, mtime)` cache and parallel LPT scanner for external
//! session discovery (`ClaudeCodeAdapter`, `CodexAdapter`, `AntigravityAdapter`, `DshAdapter`).
//!
//! Caches ONLY intrinsic transcript-file scan outputs (`id`, `first_prompt`, `cwd`, `file_last_ts`,
//! `model`, `turn_count`, `exact_turns`) plus negative scans (subagents / empty 0-turn rollouts).
//! Dynamic metadata overlays (`session_index.jsonl`, Antigravity annotations/DB, DSH `projcache`)
//! and `matches_cwd` are ALWAYS applied fresh on every discovery call.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use super::ImportSource;

const CACHE_SCHEMA_VERSION: u32 = 1;
const MAX_PARALLEL_WORKERS: usize = 8;
/// Compressed `.zst` files larger than this threshold fast-scan headers on a cold cache miss
/// (reporting `turn_count = 0`, never a bogus `1`) and get their exact turn count filled in by a
/// one-shot background thread so the first modal open never freezes on 100–800 MB archives.
pub(crate) const LARGE_ZST_BACKFILL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub size: u64,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
}

impl FileStamp {
    pub fn read(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let size = meta.len();
        let (mtime_secs, mtime_nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()))
            .unwrap_or((0, 0));
        Some(Self {
            size,
            mtime_secs,
            mtime_nanos,
        })
    }
}

/// Intrinsic scan result extracted purely from a single transcript file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedTranscriptScan {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub turn_count: usize,
    /// `true` when the transcript was scanned to EOF (so `turn_count` is exact).
    /// `false` for fast-scanned giant `.zst` files awaiting background exact backfill.
    #[serde(default = "default_true")]
    pub exact_turns: bool,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedFileEntry {
    source: String,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    /// `None` caches negative scans (Guardian subagents / 0-turn empty transcripts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scan: Option<CachedTranscriptScan>,
}

impl CachedFileEntry {
    fn matches_stamp(&self, stamp: FileStamp) -> bool {
        self.size == stamp.size
            && self.mtime_secs == stamp.mtime_secs
            && self.mtime_nanos == stamp.mtime_nanos
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ExternalCacheDisk {
    version: u32,
    entries: HashMap<String, CachedFileEntry>,
}

#[derive(Debug, Default)]
struct CacheBucket {
    loaded: bool,
    entries: HashMap<String, CachedFileEntry>,
}

fn cache_registry() -> &'static Mutex<HashMap<PathBuf, CacheBucket>> {
    static REG: OnceLock<Mutex<HashMap<PathBuf, CacheBucket>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn backfill_in_flight() -> &'static Mutex<HashSet<(PathBuf, String)>> {
    static SET: OnceLock<Mutex<HashSet<(PathBuf, String)>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn cache_path_for_home(home: &Path) -> PathBuf {
    // Only use XDG_CACHE_HOME for the real user home so isolated test fixtures using synthetic
    // temp `home` paths stay completely self-contained and never touch host caches.
    let real_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if real_home.as_deref() == Some(home) {
        workbench_proto::anix_agent_cache_dir()
            .unwrap_or_else(|_| home.join(".cache").join("anix-agent"))
            .join("external-sessions-v1.json")
    } else {
        home.join(".cache")
            .join("anix-agent")
            .join("external-sessions-v1.json")
    }
}

fn load_bucket_locked(map: &mut HashMap<PathBuf, CacheBucket>, cache_path: &Path) {
    let bucket = map.entry(cache_path.to_path_buf()).or_default();
    if bucket.loaded {
        return;
    }
    bucket.loaded = true;
    if let Ok(raw) = fs::read(cache_path)
        && let Ok(disk) = serde_json::from_slice::<ExternalCacheDisk>(&raw)
        && disk.version == CACHE_SCHEMA_VERSION
    {
        bucket.entries = disk.entries;
    }
}

fn persist_entries(cache_path: &Path, entries: &HashMap<String, CachedFileEntry>) {
    let disk = ExternalCacheDisk {
        version: CACHE_SCHEMA_VERSION,
        entries: entries.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&disk) {
        let _ = workbench_proto::write_file_atomic_0600(cache_path, &bytes);
    }
}

/// Look up `paths` in the persistent `(size, mtime)` cache, parallel-scan misses using LPT
/// (largest-file-first) work stealing, update & persist the cache, and optionally launch a
/// one-shot background backfill for any giant `.zst` files that were fast-scanned (`exact_turns == false`).
///
/// Returns results aligned 1:1 with `paths`.
pub(crate) fn scan_transcripts_cached<F, B>(
    home: &Path,
    source: ImportSource,
    paths: &[PathBuf],
    scan_fn: F,
    exact_backfill_fn: Option<B>,
) -> Vec<Option<CachedTranscriptScan>>
where
    F: Fn(&Path, FileStamp) -> Option<CachedTranscriptScan> + Sync,
    B: Fn(&Path) -> Option<CachedTranscriptScan> + Send + Sync + 'static,
{
    let cache_path = cache_path_for_home(home);
    let source_key = source.id();

    let stamps: Vec<Option<FileStamp>> = paths.iter().map(|p| FileStamp::read(p)).collect();
    let keys: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    let mut results: Vec<Option<CachedTranscriptScan>> = vec![None; paths.len()];
    let mut misses: Vec<(usize, FileStamp)> = Vec::new();
    let mut needs_backfill: Vec<(PathBuf, FileStamp)> = Vec::new();

    // 1. Read cache hits under lock (fast O(N) hash lookups, zero disk reads after warm-up).
    {
        let mut reg = cache_registry().lock().unwrap_or_else(|e| e.into_inner());
        load_bucket_locked(&mut reg, &cache_path);
        let bucket = reg.get(&cache_path).expect("bucket loaded");
        for i in 0..paths.len() {
            let Some(stamp) = stamps[i] else {
                continue;
            };
            if let Some(entry) = bucket.entries.get(&keys[i])
                && entry.matches_stamp(stamp)
            {
                if let Some(ref scan) = entry.scan
                    && !scan.exact_turns
                {
                    needs_backfill.push((paths[i].clone(), stamp));
                }
                results[i] = entry.scan.clone();
            } else {
                misses.push((i, stamp));
            }
        }
    }

    // 2. Parallel-scan cache misses with LPT (largest file first) work stealing.
    let mut scanned_misses: Vec<(usize, FileStamp, Option<CachedTranscriptScan>)> = Vec::new();
    if !misses.is_empty() {
        misses.sort_by_key(|a| std::cmp::Reverse(a.1.size));
        let worker_count = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, MAX_PARALLEL_WORKERS)
            .min(misses.len());

        if worker_count <= 1 {
            scanned_misses = misses
                .iter()
                .map(|&(idx, stamp)| (idx, stamp, scan_fn(&paths[idx], stamp)))
                .collect();
        } else {
            let next_idx = AtomicUsize::new(0);
            let out_slots: Mutex<Vec<(usize, FileStamp, Option<CachedTranscriptScan>)>> =
                Mutex::new(Vec::with_capacity(misses.len()));
            thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let m_idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if m_idx >= misses.len() {
                                break;
                            }
                            let (orig_idx, stamp) = misses[m_idx];
                            let scan = scan_fn(&paths[orig_idx], stamp);
                            local.push((orig_idx, stamp, scan));
                        }
                        if !local.is_empty() {
                            let mut guard = out_slots.lock().unwrap_or_else(|e| e.into_inner());
                            guard.extend(local);
                        }
                    });
                }
            });
            scanned_misses = out_slots.into_inner().unwrap_or_else(|e| e.into_inner());
        }
    }

    // 3. Merge newly scanned entries + prune deleted files belonging to `source`, then persist.
    let live_keys: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let mut dirty = !scanned_misses.is_empty();
    let snapshot_to_persist = {
        let mut reg = cache_registry().lock().unwrap_or_else(|e| e.into_inner());
        load_bucket_locked(&mut reg, &cache_path);
        let bucket = reg.get_mut(&cache_path).expect("bucket loaded");

        let before = bucket.entries.len();
        bucket
            .entries
            .retain(|k, v| v.source != source_key || live_keys.contains(k.as_str()));
        if bucket.entries.len() != before {
            dirty = true;
        }

        for (orig_idx, stamp, scan) in scanned_misses {
            if let Some(ref s) = scan
                && !s.exact_turns
            {
                needs_backfill.push((paths[orig_idx].clone(), stamp));
            }
            results[orig_idx] = scan.clone();
            bucket.entries.insert(
                keys[orig_idx].clone(),
                CachedFileEntry {
                    source: source_key.to_owned(),
                    size: stamp.size,
                    mtime_secs: stamp.mtime_secs,
                    mtime_nanos: stamp.mtime_nanos,
                    scan,
                },
            );
        }

        if dirty {
            Some(bucket.entries.clone())
        } else {
            None
        }
    };

    if let Some(entries) = snapshot_to_persist {
        persist_entries(&cache_path, &entries);
    }

    // 4. One-shot background exact backfill for any giant `.zst` files that were fast-scanned.
    if !needs_backfill.is_empty()
        && let Some(backfill_fn) = exact_backfill_fn
    {
        let flight_key = (cache_path.clone(), source_key.to_owned());
        let acquired = {
            let mut g = backfill_in_flight()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.insert(flight_key.clone())
        };
        if acquired {
            let bg_cache_path = cache_path;
            let bg_source = source_key.to_owned();
            let _ = thread::Builder::new()
                .name(format!("anix-ext-backfill-{source_key}"))
                .spawn(move || {
                    struct ResetFlag((PathBuf, String));
                    impl Drop for ResetFlag {
                        fn drop(&mut self) {
                            let mut g = backfill_in_flight()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            g.remove(&self.0);
                        }
                    }
                    let _reset = ResetFlag(flight_key);

                    needs_backfill.sort_by_key(|a| std::cmp::Reverse(a.1.size));
                    let workers = thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(2)
                        .clamp(1, 4)
                        .min(needs_backfill.len());
                    let next_idx = AtomicUsize::new(0);
                    let completed: Mutex<Vec<(String, FileStamp, Option<CachedTranscriptScan>)>> =
                        Mutex::new(Vec::with_capacity(needs_backfill.len()));

                    thread::scope(|scope| {
                        for _ in 0..workers {
                            scope.spawn(|| {
                                let mut local = Vec::new();
                                loop {
                                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                                    if i >= needs_backfill.len() {
                                        break;
                                    }
                                    let (ref p, expected_stamp) = needs_backfill[i];
                                    let Some(cur_stamp) = FileStamp::read(p) else {
                                        continue;
                                    };
                                    let stamp = if cur_stamp == expected_stamp {
                                        expected_stamp
                                    } else {
                                        cur_stamp
                                    };
                                    let scan = backfill_fn(p);
                                    local.push((p.to_string_lossy().into_owned(), stamp, scan));
                                }
                                if !local.is_empty() {
                                    let mut g = completed.lock().unwrap_or_else(|e| e.into_inner());
                                    g.extend(local);
                                }
                            });
                        }
                    });

                    let done = completed.into_inner().unwrap_or_else(|e| e.into_inner());
                    if done.is_empty() {
                        return;
                    }
                    let snapshot = {
                        let mut reg = cache_registry().lock().unwrap_or_else(|e| e.into_inner());
                        load_bucket_locked(&mut reg, &bg_cache_path);
                        let bucket = reg.get_mut(&bg_cache_path).expect("bucket loaded");
                        for (key, stamp, scan) in done {
                            bucket.entries.insert(
                                key,
                                CachedFileEntry {
                                    source: bg_source.clone(),
                                    size: stamp.size,
                                    mtime_secs: stamp.mtime_secs,
                                    mtime_nanos: stamp.mtime_nanos,
                                    scan,
                                },
                            );
                        }
                        bucket.entries.clone()
                    };
                    persist_entries(&bg_cache_path, &snapshot);
                });
        }
    }

    results
}

/// Fast byte-slice substring search (avoids UTF-8 validation & String allocations when prefiltering
/// raw JSONL lines during transcript scanning).
#[inline]
pub(crate) fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut i = 0;
    while i <= limit {
        if let Some(rel) = haystack[i..=limit].iter().position(|&b| b == first) {
            let pos = i + rel;
            if &haystack[pos..pos + needle.len()] == needle {
                return true;
            }
            i = pos + 1;
        } else {
            return false;
        }
    }
    false
}
