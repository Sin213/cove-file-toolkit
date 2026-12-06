use crate::index::{FileIndex, RootMeta};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Bumped any time the on-disk shape of the cache changes. Loads from a
/// different version are rejected (caller decides whether to rebuild).
///
/// v3: `root_meta` is required for correctness — entries carry root_id and
/// the loader needs per-root metadata to populate FileIndex.roots and emit
/// SearchHits with non-empty `root_path`. Earlier v2 caches that pre-date
/// the multi-root patch may deserialize with an empty `root_meta` and would
/// produce inconsistent state, so we reject them and force a rebuild.
const CACHE_SCHEMA_VERSION: u32 = 3;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedRootMeta {
    pub id: String,
    pub path: String,
    pub canonical_path: String,
    #[serde(default)]
    pub item_count: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CacheInfo {
    /// Schema version of this cache file. Missing/older = legacy v1 cache.
    #[serde(default)]
    pub schema_version: u32,
    /// Legacy field — kept for tolerant deserialization. Prefer `roots`.
    #[serde(default)]
    pub root: String,
    pub timestamp: i64,
    pub entry_count: usize,
    /// Canonical paths covered by the cache. Surfaced to the UI.
    #[serde(default)]
    pub roots: Vec<String>,
    /// Stable per-root metadata so cache can be filtered by current
    /// configured/enabled root_ids on autoload.
    #[serde(default)]
    pub root_meta: Vec<CachedRootMeta>,
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    p: String,
    n: String,
    s: u64,
    m: i64,
    d: bool,
    /// Owning root id. Empty for legacy v1 entries.
    #[serde(default)]
    r: String,
}

#[derive(Serialize)]
struct CacheEntryRef<'a> {
    p: &'a str,
    n: &'a str,
    s: u64,
    m: i64,
    d: bool,
    r: &'a str,
}

fn cache_dir() -> Option<PathBuf> {
    if crate::portable::is_portable() {
        Some(crate::portable::portable_data_dir("cove-file-toolkit").join("cache"))
    } else {
        dirs::cache_dir().map(|d| d.join("cove-file-toolkit"))
    }
}

fn cache_data_path_in(dir: &Path) -> PathBuf {
    dir.join("index_cache.json")
}

fn cache_info_path_in(dir: &Path) -> PathBuf {
    dir.join("index_cache_info.json")
}

pub fn cache_exists_in_dir(dir: &Path) -> bool {
    cache_data_path_in(dir).is_file() || cache_info_path_in(dir).is_file()
}

pub fn cache_exists() -> bool {
    cache_dir().is_some_and(|d| cache_exists_in_dir(&d))
}

fn replace_file_from_temp(tmp_path: &Path, target: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::fs::rename(tmp_path, target).map_err(|e| {
            let _ = std::fs::remove_file(tmp_path);
            format!("Commit cache file: {e}")
        })
    }
    #[cfg(not(unix))]
    {
        if std::fs::rename(tmp_path, target).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(target);
        std::fs::rename(tmp_path, target).map_err(|e| {
            let _ = std::fs::remove_file(tmp_path);
            format!("Commit cache file: {e}")
        })
    }
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Timestamp policy for persisted cache writes.
#[derive(Clone, Copy, Debug)]
pub enum CacheTimestamp {
    /// Stamp with the current wall-clock time (used after a full scan).
    Now,
    /// Preserve the prior scan timestamp (falling back to existing on-disk
    /// metadata or `Now` only when no positive timestamp is known).
    Preserve(Option<i64>),
}

/// Save the full FileIndex (entries + root metadata) to disk.
pub fn save_cache(index: &FileIndex) -> Result<(), String> {
    let dir = cache_dir().ok_or("Cannot determine cache directory")?;
    save_cache_in_dir(&dir, index, CacheTimestamp::Now)
}

/// Save the full FileIndex while preserving the prior scan timestamp (used by
/// incremental removals so "last indexed" does not claim a full scan just ran).
pub fn save_cache_preserving_timestamp(
    index: &FileIndex,
    prior_timestamp: Option<i64>,
) -> Result<(), String> {
    let dir = cache_dir().ok_or("Cannot determine cache directory")?;
    save_cache_in_dir(&dir, index, CacheTimestamp::Preserve(prior_timestamp))
}

pub fn save_cache_in_dir(
    dir: &Path,
    index: &FileIndex,
    timestamp_policy: CacheTimestamp,
) -> Result<(), String> {
    let data_path = cache_data_path_in(dir);
    let info_path = cache_info_path_in(dir);

    std::fs::create_dir_all(dir).map_err(|e| format!("Cannot create cache dir: {e}"))?;

    let tmp_suffix = uuid::Uuid::new_v4();
    let data_tmp = dir.join(format!("index_cache.{tmp_suffix}.tmp"));
    let info_tmp = dir.join(format!("index_cache_info.{tmp_suffix}.tmp"));

    // Stream entries directly into a buffered writer without cloning every
    // entry's strings into an intermediate Vec<CacheEntry> + String.
    let mut counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    {
        let file = std::fs::File::create(&data_tmp).map_err(|e| format!("Write cache: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let write_result = (|| -> std::io::Result<()> {
            writer.write_all(b"[")?;
            for i in 0..index.len() {
                if i > 0 {
                    writer.write_all(b",")?;
                }
                let root_id = index.get_root_id(i).unwrap_or("");
                *counts.entry(root_id.to_string()).or_insert(0) += 1;
                let entry = CacheEntryRef {
                    p: index.get_parent(i).unwrap_or(""),
                    n: index.get_name(i).unwrap_or(""),
                    s: index.size[i],
                    m: index.mtime[i],
                    d: index.is_dir(i),
                    r: root_id,
                };
                serde_json::to_writer(&mut writer, &entry).map_err(std::io::Error::other)?;
            }
            writer.write_all(b"]")?;
            writer.flush()
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&data_tmp);
            return Err(format!("Write cache: {e}"));
        }
    }
    replace_file_from_temp(&data_tmp, &data_path)?;

    let root_meta: Vec<CachedRootMeta> = index
        .roots
        .values()
        .map(|m| CachedRootMeta {
            id: m.id.clone(),
            path: m.path.clone(),
            canonical_path: m.canonical_path.clone(),
            item_count: counts.get(&m.id).copied().unwrap_or(0),
        })
        .collect();

    let canonical_roots: Vec<String> =
        root_meta.iter().map(|r| r.canonical_path.clone()).collect();
    let primary = canonical_roots.first().cloned().unwrap_or_default();
    let timestamp = match timestamp_policy {
        CacheTimestamp::Now => now_epoch(),
        CacheTimestamp::Preserve(Some(ts)) if ts > 0 => ts,
        CacheTimestamp::Preserve(_) => get_cache_info_in_dir(dir)
            .map(|i| i.timestamp)
            .filter(|&t| t > 0)
            .unwrap_or_else(now_epoch),
    };
    let info = CacheInfo {
        schema_version: CACHE_SCHEMA_VERSION,
        root: primary,
        timestamp,
        entry_count: index.len(),
        roots: canonical_roots,
        root_meta,
    };
    let info_json =
        serde_json::to_string_pretty(&info).map_err(|e| format!("Serialize info: {e}"))?;
    if let Err(e) = std::fs::write(&info_tmp, info_json) {
        let _ = std::fs::remove_file(&info_tmp);
        return Err(format!("Write info: {e}"));
    }
    replace_file_from_temp(&info_tmp, &info_path)?;

    Ok(())
}

/// Load and validate the cache. `enabled_root_ids`, when present, restricts
/// the loaded index to entries owned by currently-configured + enabled
/// roots — keeping disabled/removed roots out of active search results.
/// `None` loads everything (used by callers that don't have settings).
pub fn load_cache(
    enabled_root_ids: Option<&HashSet<String>>,
) -> Result<(CacheInfo, FileIndex), String> {
    let dir = cache_dir().ok_or("No cache directory")?;
    load_cache_in_dir(&dir, enabled_root_ids)
}

pub fn load_cache_in_dir(
    dir: &Path,
    enabled_root_ids: Option<&HashSet<String>>,
) -> Result<(CacheInfo, FileIndex), String> {
    let data_path = cache_data_path_in(dir);
    let info_path = cache_info_path_in(dir);

    let info_json =
        std::fs::read_to_string(&info_path).map_err(|_| "No cached index".to_string())?;
    let mut info: CacheInfo =
        serde_json::from_str(&info_json).map_err(|e| format!("Parse cache info: {e}"))?;
    // Future-version caches we genuinely cannot read are rejected. Older
    // versions are accepted and migrated below — losing usable cached
    // entries solely because `schema_version` is older than current would
    // strand the user at "No index loaded" after upgrades.
    if info.schema_version > CACHE_SCHEMA_VERSION {
        return Err(format!(
            "Cache schema version {} is newer than supported ({}). Rebuild required.",
            info.schema_version, CACHE_SCHEMA_VERSION
        ));
    }
    if info.roots.is_empty() && !info.root.is_empty() {
        info.roots = vec![info.root.clone()];
    }

    let data_json =
        std::fs::read_to_string(&data_path).map_err(|e| format!("Read cache data: {e}"))?;
    let entries: Vec<CacheEntry> =
        serde_json::from_str(&data_json).map_err(|e| format!("Parse cache data: {e}"))?;

    // Migration: pre-v3 caches (and any current-schema cache where
    // `root_meta` got lost) carry entries without per-root metadata. Rather
    // than hard-rejecting and dumping the user at "No index loaded", we try
    // to synthesize minimal RootMeta from the legacy `roots` / `root` fields
    // and re-attribute entries with empty `r` to the primary root. If we
    // can't synthesize anything (no roots field either) we fall through to
    // the load below — `index.len() == 0` will signal the caller to rebuild.
    if !entries.is_empty() && info.root_meta.is_empty() {
        if !info.roots.is_empty() {
            eprintln!(
                "[cache] migrating legacy cache (schema_version={}, {} entries, no root_meta)",
                info.schema_version,
                entries.len()
            );
            info.root_meta = info
                .roots
                .iter()
                .map(|p| CachedRootMeta {
                    id: crate::settings::stable_root_id(p),
                    path: p.clone(),
                    canonical_path: p.clone(),
                    item_count: 0,
                })
                .collect();
        } else {
            return Err(
                "Cache is missing per-root metadata and has no recoverable roots; rebuild required."
                    .to_string(),
            );
        }
    }

    let mut index = FileIndex::default();
    // Carry over root metadata that survives the filter — anything in
    // `enabled_root_ids` (or all of them when None).
    for m in &info.root_meta {
        if enabled_root_ids
            .map(|s| s.contains(&m.id))
            .unwrap_or(true)
        {
            index.upsert_root(RootMeta {
                id: m.id.clone(),
                path: m.path.clone(),
                canonical_path: m.canonical_path.clone(),
            });
        }
    }
    // Migration helper: legacy v1 entries persist with `r` empty. After
    // synthesizing root_meta from `info.roots`, attribute these entries to
    // the primary (first) root so they survive autoload. Multi-root v1
    // caches are rare in practice; the alternative — discarding them — is
    // worse than the rough attribution.
    let primary_root_id: String = info
        .root_meta
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_default();

    let mut kept = 0usize;
    for e in &entries {
        let effective_r: &str = if e.r.is_empty() {
            primary_root_id.as_str()
        } else {
            e.r.as_str()
        };
        if effective_r.is_empty() {
            continue;
        }
        if let Some(set) = enabled_root_ids {
            if !set.contains(effective_r) {
                continue;
            }
        }
        // Drop any entry whose root_id can't be mapped back to a RootMeta
        // we just loaded — its SearchHit would otherwise carry an empty
        // `root_path`. Realistic only for hand-edited / corrupt caches,
        // since `save_cache` derives root_meta from index.roots; cheap
        // safety net.
        if !index.roots.contains_key(effective_r) {
            continue;
        }
        index.push(&e.p, &e.n, e.s, e.m, e.d, effective_r);
        kept += 1;
    }
    info.entry_count = kept;
    // Surface only the active (enabled) roots in the returned CacheInfo so
    // callers — and anything that displays `info.roots` / `info.root_meta`
    // — don't see disabled or removed roots after autoload.
    if let Some(set) = enabled_root_ids {
        info.root_meta.retain(|m| set.contains(&m.id));
        info.roots = info
            .root_meta
            .iter()
            .map(|m| m.canonical_path.clone())
            .collect();
    }

    Ok((info, index))
}

pub fn get_cache_info_in_dir(dir: &Path) -> Option<CacheInfo> {
    let path = cache_info_path_in(dir);
    let json = std::fs::read_to_string(path).ok()?;
    let mut info: CacheInfo = serde_json::from_str(&json).ok()?;
    if info.roots.is_empty() && !info.root.is_empty() {
        info.roots = vec![info.root.clone()];
    }
    Some(info)
}

pub fn get_cache_info() -> Option<CacheInfo> {
    let dir = cache_dir()?;
    get_cache_info_in_dir(&dir)
}

pub fn clear_cache_in_dir(dir: &Path) -> Result<(), String> {
    let data = cache_data_path_in(dir);
    if data.exists() {
        let _ = std::fs::remove_file(&data);
    }
    let info = cache_info_path_in(dir);
    if info.exists() {
        let _ = std::fs::remove_file(&info);
    }
    Ok(())
}

pub fn clear_cache() -> Result<(), String> {
    if let Some(d) = cache_dir() {
        clear_cache_in_dir(&d)?;
    }
    Ok(())
}
